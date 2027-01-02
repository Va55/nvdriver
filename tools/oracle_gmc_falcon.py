"""What `oracle_gmc_hs_binary.py` and `oracle_gmc_generic_bl.py` share: both cut a GSP falcon procedure out of NVIDIA's
open kernel modules, compile it with the tree's flags against a logging register file and record the trace.

The C harness (`HARNESS`) is the register file, the TU102 HAL bodies as macros (`registerBase + offset`, `GPU_REG_*`
absolute), and the HAL calls that are whole procedures of their own (processor-suspend wait, falcon reset, start, wait
for halt, core resume), which log their name and can be made to fail. A tool fills the `@@...@@` slots: the headers its
register layout needs, its own state and macros, the functions, the cases. `main` is the shared command line.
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

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group, termination_as_exit  # noqa: E402

COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30
ROOT = Path(__file__).resolve().parents[1]


def default_out(version: str, name: str) -> Path:
    """`src/nvidia/src/profile/v<release>/vectors/<name>.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / f"{name}.rs"


HARNESS = r"""
#include <stdatomic.h>
#include <stdio.h>
#include <stddef.h>
#include <string.h>
@@PRELUDE@@
#include "gpu/falcon/kernel_falcon.h"
@@HEADERS@@

static NvU32 regFile[0x4000];
static const char *failStep = "";
@@STATE@@
static NvU32 rd(NvU32 a)
{
    NvU32 v = regFile[(a - 0x110000) / 4];
@@RD_FILTER@@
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
#undef GPU_REG_RD32
#define GPU_REG_RD32(g, a) rd(a)
#undef GPU_REG_WR32
#define GPU_REG_WR32(g, a, v) wr((a), (v))
#undef kflcnRegRead_HAL
#define kflcnRegRead_HAL(g, f, o) rd((f)->registerBase + (o))
#undef kflcnRegWrite_HAL
#define kflcnRegWrite_HAL(g, f, o, v) wr((f)->registerBase + (o), (v))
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
@@MACROS@@

@@FUNCS@@

int main(void)
{
@@MAIN@@
    return 0;
}
"""


def harness(root: Path, slots: dict) -> str:
    """`HARNESS` with the tree's own macro prelude and the tool's slots (`HEADERS`, `STATE`, `RD_FILTER`, `MACROS`,
    `FUNCS`, `MAIN`; an absent one is empty)."""
    prelude = [line for line in (root / "src/nvidia" / PRELUDE_SOURCE).read_text().splitlines()[:150]
               if re.match(r"#(include|define|undef)\b", line)]
    text = HARNESS
    for k, v in {"PRELUDE": "\n".join(prelude), "HEADERS": "", "STATE": "", "RD_FILTER": "", "MACROS": "",
                 "FUNCS": "", "MAIN": "", **slots}.items():
        text = text.replace(f"@@{k}@@", v)
    return text


def run_bounded(
    cmd: list[str], *, timeout: int, cwd: Path | None = None, check: bool = False
) -> subprocess.CompletedProcess[str]:
    with termination_as_exit():
        return run_process_group(
            cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout, check=check,
            termination_grace=0.25,
        )


def run(root: Path, text: str, exe_name: str) -> str:
    """Compiles the harness with the tree's flags and returns what it prints."""
    rm = root / "src/nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        src, exe = Path(tmp) / f"{exe_name}.c", Path(tmp) / exe_name
        src.write_text(text)
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), "-I", str(rm / "arch/nvalloc/common/inc"),
                 "-I", str(root / "src/common/inc/swref")]
        r = run_bounded(["gcc", *flags, "-include", "stdatomic.h", str(src), "-o", str(exe)],
                        cwd=rm, timeout=COMPILE_TIMEOUT)
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-8000:])
            raise SystemExit("compile failed")
        return run_bounded([str(exe)], timeout=PROBE_TIMEOUT, check=True).stdout


def header(script: str, version: str, sources: str) -> str:
    return (f"// Generated by tools/{script} from NVIDIA open-gpu-kernel-modules {version} "
            f"({sources}); do not edit.")


def trace_lines(trace: str) -> list:
    return ["#[rustfmt::skip]", "pub(super) const TRACE: &[&str] = &[",
            *[f'    "{line}",' for line in trace.splitlines()], "];"]


def main(doc: str, name: str, label: str, record, render) -> int:
    """The tools' command line: `record(root)` is the reference trace, `render(trace, version)` the vectors file
    `name`.rs."""
    ap = argparse.ArgumentParser(description=doc, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("OPEN_GPU_ROOT", ""))
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--out", help="vectors file (default: the release's profile vectors directory)")
    ap.add_argument("--print", action="store_true", help="print the reference trace instead of writing it")
    args = ap.parse_args()
    root = Path(args.root).resolve() if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print("need --root or OPEN_GPU_ROOT pointing at an open-gpu-kernel-modules checkout")
        return 2
    version = tree_version(root)
    out = Path(args.out) if args.out else default_out(version, name)
    trace = record(root)
    if args.print:
        sys.stdout.write(trace)
        return 0
    text = render(trace, version)
    if args.check:
        same = out.is_file() and out.read_text() == text
        print(f"{label} vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0
