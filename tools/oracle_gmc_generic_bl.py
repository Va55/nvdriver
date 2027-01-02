#!/usr/bin/env python3
"""Record NVIDIA's `EXEC_GENERIC_BOOTLOADER` handler (`kgspLoadAndExecuteGenericBootloader_TU102`) for `gsp_gmc.rs`.

`kgspLoadAndExecuteGenericBootloader_TU102`, `s_setupLoader`, `s_setupLoaderAperture`, `s_dmemCopyTo_TU102` and
`s_imemCopyTo_TU102` are cut out of `src/kernel/gpu/gsp/arch/turing/kernel_gsp_falcon_tu102.c`, and
`kflcnDisableCtxReq_TU102`, `kflcnMaskImemAddr_TU102` and `kflcnMaskDmemAddr_TU102` out of
`src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c`, of NVIDIA's open kernel modules at a GMCAPI release
tag, and compiled with the tree's flags and the TU102 register headers (the harness is `oracle_gmc_falcon.py`'s);
the GSP falcon is configured as `kgspConfigureFalcon_TU102` does.
`ksec2GetGenericBlUcode_HAL` hands out a stand-in bootloader (a patterned image, start tag 0xfd and the case's
code size), so the trace shows the IMEM placement and tagging for aligned and unaligned code sizes.

Scenarios: every aperture (FB, cached and uncached system memory) and refused ones, `ctxDma` 0, 7 and 8, a wrong
descriptor size, each composite step failing, a TRANSCFG with stray bits, and an IMEM smaller than the
bootloader. Output: `src/nvidia/src/profile/v<release>/vectors/generic_bl.rs`, replayed by `gsp_gmc_tests.rs`
against `exec_generic_bootloader`.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_generic_bl.py --check
    OPEN_GPU_ROOT=... python3 tools/oracle_gmc_generic_bl.py --out /tmp/generic_bl.rs

`--check` compares with the tracked vectors without writing; `--out` writes a scratch file. The tracked vectors are
updated only by `tools/driver_profile.py add`, which also records their digest in the profile's `facts.json`
(writing them here leaves that digest stale, and `driver_profile.py generate --check` refuses the profile).
"""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import oracle_gmc_falcon as falcon  # noqa: E402
from oracle_gmc_static_info import function  # noqa: E402

# bootloader stand-in: image bytes (i * 29 + 11) & 0xff, start tag 0xfd
BL_IMAGE_BYTES = 0x300
BL_START_TAG = 0xfd
ADDR_SYSMEM, ADDR_FBMEM = 1, 2
CACHED, UNCACHED = 0, 1
HWCFG = 0x0420_0100  # IMEM_SIZE 0x100 blocks, stray bits above it
# (name, [ctxDma, dmemDescSize, addrSpace, cpuCacheAttrib, HWCFG, TRANSCFG(ctxDma) before, BL code size], fail)
BASE = [4, 0x54, ADDR_FBMEM, UNCACHED, HWCFG, 0, 0x200]


def case(name, fail="", **kw):
    p = list(BASE)
    for k, v in kw.items():
        p[["ctx", "size", "space", "cache", "hwcfg", "cfg", "code"].index(k)] = v
    return (name, p, fail)


CASES = [
    case("fb"),
    case("sysmem_cached", space=ADDR_SYSMEM, cache=CACHED),
    case("sysmem_uncached", space=ADDR_SYSMEM, cache=UNCACHED),
    case("sysmem_bad_cache", space=ADDR_SYSMEM, cache=2),
    case("unknown_space", space=0),
    case("ctx_dma_0", ctx=0),
    case("ctx_dma_7", ctx=7),
    case("ctx_dma_8", ctx=8),
    case("desc_size_wrong", size=0x50),
    case("transcfg_stray_bits", cfg=0xa5a5_a5a7),
    case("code_size_unaligned", code=0x1f4),
    case("imem_smaller_than_bl", hwcfg=0x1),
    case("suspend_fails", "SUSPEND"),
    case("reset_fails", "RESET"),
    case("halt_fails", "HALT"),
    case("resume_fails", "RESUME"),
]

HEADERS = '''#include "gpu/sec2/kernel_sec2.h"
#include "rmflcnbl.h"
#include "rmgspseq.h"
#include "published/turing/tu102/dev_falcon_v4.h"
#include "published/turing/tu102/dev_fbif_v4.h"'''

STATE = f"""static RM_FLCN_BL_DESC blDesc;
static NvU8 blImg[{BL_IMAGE_BYTES}];
static NV_STATUS getBl(const RM_FLCN_BL_DESC **ppDesc, const NvU8 **ppImg)
{{
    *ppDesc = &blDesc;
    *ppImg = blImg;
    return NV_OK;
}}"""

MACROS = r"""#undef NV_ASSERT_FAILED
#define NV_ASSERT_FAILED(m) do { } while (0)
#undef NV_ASSERT_OR_RETURN
#define NV_ASSERT_OR_RETURN(c, s) do { if (!(c)) return (s); } while (0)
#undef kflcnMaskImemAddr_HAL
#define kflcnMaskImemAddr_HAL(g, f, a) kflcnMaskImemAddr_TU102(g, f, a)
#undef kflcnMaskDmemAddr_HAL
#define kflcnMaskDmemAddr_HAL(g, f, a) kflcnMaskDmemAddr_TU102(g, f, a)
#undef ksec2GetGenericBlUcode_HAL
#define ksec2GetGenericBlUcode_HAL(g, s, d, i) getBl(d, i)
#undef GPU_GET_KERNEL_SEC2
#define GPU_GET_KERNEL_SEC2(g) ((KernelSec2 *)&flcn)"""

MAIN = f"""    static GspLoadExecGenericBootloaderParams p;
    NV_STATUS s;
    unsigned i;
    flcn.registerBase = 0x110000;
    flcn.fbifBase = 0x110600;
    for (i = 0; i < sizeof(blImg); i++) blImg[i] = (NvU8)(i * 29 + 11);
    blDesc.blStartTag = {BL_START_TAG:#x};
"""


def c_case(name, params, fail):
    ctx, size, space, cache, hwcfg, cfg, code = params
    cfg_idx = (0x600 + 4 * ctx) // 4
    pre = f"regFile[{cfg_idx}] = {cfg:#x}u; " if ctx < 8 else ""
    return (f'    memset(regFile, 0, sizeof(regFile)); regFile[0x624 / 4] = 0x5a5a5a5a; regFile[0x108 / 4] = {hwcfg:#x}u; '
            f'{pre}memset(&p, 0, sizeof(p)); '
            f'for (i = 0; i < sizeof(p.dmemDesc); i++) ((NvU8 *)&p.dmemDesc)[i] = (NvU8)(i * 7 + 3); '
            f'p.dmemDesc.ctxDma = {ctx}; p.dmemDescSize = {size:#x}; p.addrSpace = {space}; '
            f'p.cpuCacheAttrib = {cache}; blDesc.blImgHeader.blCodeSize = {code:#x}; failStep = "{fail}"; '
            f'printf("case {name}\\n"); s = kgspLoadAndExecuteGenericBootloader_TU102(NULL, NULL, &p); '
            'printf("-> %u\\n", (unsigned)s);')


def record(root: Path) -> str:
    rm = root / "src/nvidia"
    src = (rm / "src/kernel/gpu/gsp/arch/turing/kernel_gsp_falcon_tu102.c").read_text()
    flcn = (rm / "src/kernel/gpu/falcon/arch/turing/kernel_falcon_tu102.c").read_text()
    funcs = [function(flcn, n) for n in ("kflcnDisableCtxReq_TU102", "kflcnMaskImemAddr_TU102",
                                         "kflcnMaskDmemAddr_TU102")]
    funcs += [function(src, n) for n in ("s_dmemCopyTo_TU102", "s_imemCopyTo_TU102", "s_setupLoaderAperture",
                                        "s_setupLoader", "kgspLoadAndExecuteGenericBootloader_TU102")]
    text = falcon.harness(root, {"HEADERS": HEADERS, "STATE": STATE, "MACROS": MACROS, "FUNCS": "\n\n".join(funcs),
                                 "MAIN": MAIN + "\n".join(c_case(*c) for c in CASES)})
    return falcon.run(root, text, "genbl_ref")


def render(trace: str, version: str) -> str:
    lines = [
        falcon.header("oracle_gmc_generic_bl.py", version, "kernel_gsp_falcon_tu102.c, kernel_falcon_tu102.c"),
        f"/// The stand-in bootloader: {BL_IMAGE_BYTES:#x} bytes `(i * 29 + 11) & 0xff`, start tag {BL_START_TAG:#x}.",
        f"pub(super) const BL_IMAGE_BYTES: usize = {BL_IMAGE_BYTES:#x};",
        f"pub(super) const BL_START_TAG: u32 = {BL_START_TAG:#x};",
        "/// (name, [ctxDma, dmemDescSize, addrSpace, cpuCacheAttrib, HWCFG, TRANSCFG(ctxDma) before, BL code size],",
        "/// failing step); the descriptor's bytes are `(i * 7 + 3) & 0xff` with ctxDma at 0x20",
        "#[rustfmt::skip]",
        "pub(super) const CASES: &[(&str, [u32; 7], &str)] = &[",
        *[f'    ("{n}", [{", ".join(hex(v) for v in p)}], "{f}"),' for n, p, f in CASES],
        "];",
        *falcon.trace_lines(trace),
    ]
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    raise SystemExit(falcon.main(__doc__, "generic_bl", "generic bootloader", record, render))
