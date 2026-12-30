#!/usr/bin/env python3
"""Record NVIDIA's 615.71.09 `EXEC_HS_BINARY` handler (`kgspLoadAndExecuteHsBinary_GA102`) for `gsp_615.rs`.

`kgspLoadAndExecuteHsBinary_GA102`, `s_dmaTransfer_GA102`, `s_dmaPoll_GA102`, `s_dmaPollCondFunc` and
`_kgspSetupPkcParams` are cut out of `src/kernel/gpu/gsp/arch/ampere/kernel_gsp_falcon_ga102.c`, and
`kflcnDisableCtxReq_TU102` out of `src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c` (the AD10x HAL), of
NVIDIA's open kernel modules at tag 615.71.09, and compiled with the tree's flags and register headers. Register
access goes through the AD10x HAL bodies (`kflcnRegWrite_TU102`: `registerBase + offset`,
`kflcnRiscvRegWrite_TU102`: `riscvRegisterBase + offset`, `GPU_REG_*`: absolute) into a logging register file; the
GSP falcon is configured as `kgspConfigureFalcon_GA102` does. The HAL calls that are whole procedures of their own
(processor-suspend wait, falcon reset, start, wait for halt, core resume) log their name and can be made to fail;
`gpuTimeoutCondWait` checks its condition up to three times.

Scenarios: IMEM/DMEM sizes that are and are not block multiples, a DMEM VA and `FLCN_DMEM_VA_INVALID`, addresses
above 4 GiB and over the 41-bit `DMATRFBASE1` range, ucode IDs over 8 bits, each composite step failing, and DMA
queues that are full for a while or for good. Output: `src/nvidia/src/gpu/gsp_615_hs_vectors.rs`, replayed by
`gsp_615_gmc_tests.rs` against `exec_hs_binary`.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_hs_binary.py [--check]
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import DEFINES, PRELUDE_SOURCE, makefile_flags, tree_version  # noqa: E402
from oracle_gmc_static_info import function  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group, termination_as_exit  # noqa: E402

COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def _run_bounded(
    cmd: list[str], *, timeout: int, cwd: Path | None = None, check: bool = False
) -> subprocess.CompletedProcess[str]:
    with termination_as_exit():
        return run_process_group(
            cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout, check=check,
            termination_grace=0.25,
        )

ROOT = Path(__file__).resolve().parents[1]
# the release whose tree is being read (set by main; the generated header names it)
TREE = {"version": ""}


def default_out(version: str) -> Path:
    """`src/nvidia/src/profile/v<release>/vectors/hs_binary.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / "hs_binary.rs"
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

HARNESS = r"""
#include <stdatomic.h>
#include <stdio.h>
#include <stddef.h>
#include <string.h>
@@PRELUDE@@
#include "gpu/falcon/kernel_falcon.h"
#include "rmgspseq.h"
#include "published/ampere/ga102/dev_falcon_v4.h"
#include "published/ampere/ga102/dev_falcon_second_pri.h"
#include "published/ampere/ga102/dev_fbif_v4.h"

static NvU32 regFile[0x4000];
static const char *dmaMode = "idle";
static int dmaReads;
static const char *failStep = "";

static NvU32 rd(NvU32 a)
{
    NvU32 v = regFile[(a - 0x110000) / 4];
    if (a == 0x110118) {               /* DMATRFCMD: FULL bit 0, IDLE bit 1 */
        dmaReads++;
        if (!strcmp(dmaMode, "idle")) v = 2;
        else if (!strcmp(dmaMode, "busy2")) v = (dmaReads % 3 == 0) ? 2 : 1;
        else v = 1;
    }
    printf("R %u %u\n", a, v);
    return v;
}
static void wr(NvU32 a, NvU32 v) { printf("W %u %u\n", a, v); regFile[(a - 0x110000) / 4] = v; }
static NV_STATUS op(const char *name) { printf("%s\n", name); return strcmp(failStep, name) ? NV_OK : NV_ERR_TIMEOUT; }

static KernelFalcon flcn;

#undef NV_PRINTF
#define NV_PRINTF(...) do { } while (0)
#undef DBG_BREAKPOINT
#define DBG_BREAKPOINT() do { } while (0)
#undef NV_ASSERT_OK_OR_RETURN
#define NV_ASSERT_OK_OR_RETURN(e) do { NV_STATUS s_ = (e); if (s_ != NV_OK) return s_; } while (0)
#undef NV_CHECK_OK_OR_RETURN
#define NV_CHECK_OK_OR_RETURN(l, e) do { NV_STATUS s_ = (e); if (s_ != NV_OK) return s_; } while (0)
#undef GPU_REG_RD32
#define GPU_REG_RD32(g, a) rd(a)
#undef GPU_REG_WR32
#define GPU_REG_WR32(g, a, v) wr((a), (v))
#undef kflcnRegRead_HAL
#define kflcnRegRead_HAL(g, f, o) rd((f)->registerBase + (o))
#undef kflcnRegWrite_HAL
#define kflcnRegWrite_HAL(g, f, o, v) wr((f)->registerBase + (o), (v))
#undef kflcnRiscvRegWrite_HAL
#define kflcnRiscvRegWrite_HAL(g, f, o, v) wr((f)->riscvRegisterBase + (o), (v))
#undef kflcnDisableCtxReq_HAL
#define kflcnDisableCtxReq_HAL(g, f) kflcnDisableCtxReq_TU102(g, f)
#undef kgspWaitForProcessorSuspend_HAL
#define kgspWaitForProcessorSuspend_HAL(g, k, b) op("SUSPEND")
#undef kflcnReset_HAL
#define kflcnReset_HAL(g, f) op("RESET")
#undef kflcnStartCpu_HAL
#define kflcnStartCpu_HAL(g, f) (void)op("START")
#undef kflcnWaitForHalt_HAL
#define kflcnWaitForHalt_HAL(g, f, t, fl) op("HALT")
#undef kgspExecuteCoreResume_HAL
#define kgspExecuteCoreResume_HAL(g, k) op("RESUME")
#undef staticCast
#define staticCast(p, T) (&flcn)
#undef gpuTimeoutCondWait
#define gpuTimeoutCondWait(g, fn, data, t) condWait(g, fn, data)
static NV_STATUS condWait(OBJGPU *g, GpuWaitConditionFunc *fn, void *data)
{
    int i;
    for (i = 0; i < 3; i++)
        if (fn(g, data)) return NV_OK;
    return NV_ERR_TIMEOUT;
}

@@FUNCS@@

int main(void)
{
    GspLoadExecHsBinaryParams p;
    NV_STATUS s;
    flcn.registerBase = 0x110000;
    flcn.riscvRegisterBase = 0x111000;
    flcn.fbifBase = 0x110600;
@@CASES@@
    return 0;
}
"""


def c_case(name, params, fail, mode):
    names = ["imemPhysAddr", "dmemPhysAddr", "ucodeImemVA", "ucodeImemPA", "ucodeImemSize", "ucodeDmemVA",
             "ucodeDmemPA", "ucodeDmemSize", "hsSigDmemAddr", "engineIdMask", "ucodeId"]
    sets = " ".join(f"p.{n} = {v:#x}ull;" for n, v in zip(names, params, strict=True))
    return (f'    memset(regFile, 0, sizeof(regFile)); regFile[0x600 / 4] = 0xffffffffu; regFile[0x624 / 4] = 0x5a5a5a5a; '
            f'memset(&p, 0, sizeof(p)); {sets} failStep = "{fail}"; dmaMode = "{mode}"; dmaReads = 0; '
            f'printf("case {name}\\n"); s = kgspLoadAndExecuteHsBinary_GA102(NULL, NULL, &p); '
            'printf("-> %u\\n", (unsigned)s);')


def harness(root: Path) -> str:
    rm = root / "src/nvidia"
    prelude = [line for line in (rm / PRELUDE_SOURCE).read_text().splitlines()[:150]
               if re.match(r"#(include|define|undef)\b", line)]
    src = (rm / "src/kernel/gpu/gsp/arch/ampere/kernel_gsp_falcon_ga102.c").read_text()
    m = re.search(r"^typedef struct \{\s*KernelFalcon \*pKernelFlcn;[\s\S]*?\} DmaPollCondData;", src, re.MULTILINE)
    funcs = [m.group(0)]
    for name in ("s_dmaPollCondFunc", "s_dmaPoll_GA102", "s_dmaTransfer_GA102", "_kgspSetupPkcParams",
                 "kgspLoadAndExecuteHsBinary_GA102"):
        funcs.append(function(src, name))
    flcn = (rm / "src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c").read_text()
    funcs.insert(0, function(flcn, "kflcnDisableCtxReq_TU102"))
    text = HARNESS
    for k, v in {"PRELUDE": "\n".join(prelude), "FUNCS": "\n\n".join(funcs),
                 "CASES": "\n".join(c_case(*c) for c in CASES)}.items():
        text = text.replace(f"@@{k}@@", v)
    return text


def run(root: Path) -> str:
    rm = root / "src/nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        src, exe = Path(tmp) / "hs_ref.c", Path(tmp) / "hs_ref"
        src.write_text(harness(root))
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), "-I", str(rm / "arch/nvalloc/common/inc"),
                 "-I", str(root / "src/common/inc/swref")]
        r = _run_bounded(
            ["gcc", *flags, "-include", "stdatomic.h", str(src), "-o", str(exe)],
            cwd=rm,
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-8000:])
            raise SystemExit("compile failed")
        return _run_bounded([str(exe)], timeout=PROBE_TIMEOUT, check=True).stdout


def render(trace: str) -> str:
    lines = [
        f"// Generated by tools/oracle_gmc_hs_binary.py from NVIDIA open-gpu-kernel-modules {TREE['version']} "
        "(kernel_gsp_falcon_ga102.c, kernel_falcon_tu102.c); do not edit.",
        "/// (name, [imemPhysAddr, dmemPhysAddr, ucodeImemVA, ucodeImemPA, ucodeImemSize, ucodeDmemVA, ucodeDmemPA,",
        "/// ucodeDmemSize, hsSigDmemAddr, engineIdMask, ucodeId], failing step, DMATRFCMD pattern)",
        "#[rustfmt::skip]",
        "pub(super) const CASES: &[(&str, [u64; 11], &str, &str)] = &[",
        *[f'    ("{n}", [{", ".join(hex(v) for v in p)}], "{f}", "{m}"),' for n, p, f, m in CASES],
        "];",
        "#[rustfmt::skip]",
        "pub(super) const TRACE: &[&str] = &[",
        *[f'    "{line}",' for line in trace.splitlines()],
        "];",
    ]
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("OPEN_GPU_ROOT", ""))
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--out", help="vectors file (default: the release\'s profile vectors directory)")
    ap.add_argument("--print", action="store_true", help="print the reference trace instead of writing it")
    args = ap.parse_args()
    root = Path(args.root).resolve() if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print("need --root or OPEN_GPU_ROOT pointing at an open-gpu-kernel-modules checkout")
        return 2
    TREE["version"] = tree_version(root)
    out = Path(args.out) if args.out else default_out(TREE["version"])
    trace = run(root)
    if args.print:
        sys.stdout.write(trace)
        return 0
    text = render(trace)
    if args.check:
        same = out.is_file() and out.read_text() == text
        print("hs binary vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
