#!/usr/bin/env python3
"""The GMCAPI keys, engine map and command table of a GMCAPI-generation release (615.71.09 and later).

Reads `src/nvidia/interface/gmcapi/gmcapi_system_info{,_unstable}.h` (NVGMC_SI_*, the system info and registry
keys the kernel side sends with GMCAPI GSP_INIT) and `gmcapi_gsp_config{,_unstable}.h` (NVGMC_SC_*, the static
config keys GSP-RM answers with) of NVIDIA's open kernel modules at the release's tag. Plain values are numbers; `hi:lo` bit ranges are
fields. `engine::GMC_TO_RM` is `_NV_ENGINE_MAPPINGS` of
`src/kernel/gpu/gpu_engine_type.c` evaluated by the compiler: (NVGMC engine ID, RM_ENGINE_TYPE) for every
1:1 mapping, which is what `gpuGetRmEngineTypeFromGMCEngineId` switches over. `gmcapi::TABLE` is
`interface/gmcapi/gmcapi_table.h` expanded by the compiler the way `gmcapiDispatch` (`src/kernel/core/gmcapi_impl.c`)
expands it: per command its ID, whether the kernel side handles it (`GMCAPI_KERNEL`) or forwards it to GSP-RM
(`GMCAPI_PHYSICAL`), the request and response sizes (0 for `GMCAPI_NONE`, `DYNAMIC` for `GMCAPI_DYNAMIC`) and flags.

    python3 tools/gmc_keys.py --root DIR     # JSON; tools/driver_profile.py renders it into the profile
"""
import argparse
from collections.abc import Sequence
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import DEFINES, makefile_flags  # noqa: E402

HEADERS = {
    "si": ("gmcapi_system_info.h", "gmcapi_system_info_unstable.h"),
    "sc": ("gmcapi_gsp_config.h", "gmcapi_gsp_config_unstable.h"),
}
# the whole replacement text (comments removed before it is checked), not its first token: `0x10 + 1` must not
# read as 0x10
DEFINE = re.compile(r"^#define\s+NVGMC_(SI|SC)_(\w+)\s+(.*)$")
COMMENT = re.compile(r"/\*.*?\*/|//.*$")


CONDITIONAL = re.compile(r"^\s*#\s*(if|ifdef|ifndef|elif|else)\b")


def collect(root: Path, group: str):
    """The keys as the headers define them. The headers are read as text, so a definition that depends on the
    preprocessor (anything inside a conditional other than the include guard) or a key defined twice is refused
    rather than taken from whichever line comes last."""
    out = []
    seen = {}
    for name in HEADERS[group]:
        path = root / "src/nvidia/interface/gmcapi" / name
        lines = path.read_text().splitlines()
        conditionals = [i for i, line in enumerate(lines, 1) if CONDITIONAL.match(line)]
        if len(conditionals) > 1:  # the first is the include guard
            raise SystemExit(f"{name}: preprocessor conditionals at lines {conditionals[1:]}: the keys depend on the "
                             "build configuration; extend tools/gmc_keys.py to evaluate them with the compiler")
        for line in lines:
            m = DEFINE.match(line)
            if not m or m.group(1).lower() != group:
                continue
            key, value = m.group(2), COMMENT.sub(" ", m.group(3)).strip()
            if key in seen:
                raise SystemExit(f"{name}: NVGMC_{group.upper()}_{key} is defined again (first in {seen[key]})")
            seen[key] = name
            r = re.fullmatch(r"(\d+):(\d+)", value)
            if r:
                hi, lo = int(r.group(1)), int(r.group(2))
                if hi < lo:  # NO_FIELD (profile/gmc_keys.rs) is hi < lo: a real field must not look like it
                    raise SystemExit(f"{name}: NVGMC_{group.upper()}_{key} is {value}: hi below lo")
                out.append((key, "field", hi, lo, name))
            elif re.fullmatch(r"0x[0-9a-fA-F]+|\d+", value):
                out.append((key, "value", int(value, 0), None, name))
            else:
                raise SystemExit(f"{name}: unhandled value for NVGMC_{group.upper()}_{key}: {value}")
    return out


ENGINE_CAPS_WORDS = 3  # [u32; 3] of StaticInfo::engine_caps (src/nvidia/src/gpu/gsp_gmc.rs)
COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def _compile_and_run_probe(
    rm: Path, name: str, probe: str, label: str, extra_flags: Sequence[str] = ()
) -> str:
    with tempfile.TemporaryDirectory() as tmp:
        src, exe = Path(tmp) / f"{name}.c", Path(tmp) / name
        src.write_text(probe)
        r = subprocess.run(
            ["gcc", "-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), *extra_flags, str(src), "-o", str(exe)],
            cwd=rm,
            capture_output=True,
            text=True,
            check=False,
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-4000:])
            raise SystemExit(f"{label} probe failed")
        return subprocess.run(
            [str(exe)],
            capture_output=True,
            text=True,
            check=True,
            timeout=PROBE_TIMEOUT,
        ).stdout


def engine_map(root: Path):
    rm = root.resolve() / "src/nvidia"  # gcc runs in rm: every path handed to it is absolute
    text = (rm / "src/kernel/gpu/gpu_engine_type.c").read_text()
    m = re.search(r"^#define _NV_ENGINE_MAPPINGS[\s\S]*?(?=^/\*!)", text, re.MULTILINE)
    probe = "\n".join([
        "#include <stdatomic.h>", "#include <stdio.h>", '#include "nvtypes.h"', '#include "nvport/nvport.h"',
        '#include "ctrl/ctrl2080/ctrl2080gpu.h"', '#include "kernel/gpu/gpu_engine_type.h"',
        '#include "gmcapi/gmcapi_engine_types.h"', m.group(0),
        '#define PRINT(_nv2080, _rm, _gmc) printf("%u %u\\n", (unsigned)(_gmc), (unsigned)(_rm));',
        'int main(void) { printf("LAST %u\\n", (unsigned)RM_ENGINE_TYPE_LAST); _NV_ENGINE_MAPPINGS(PRINT, PRINT) '
        "return 0; }", ""])
    out = _compile_and_run_probe(rm, "eng", probe, "engine map")
    lines = out.splitlines()
    if not lines or not lines[0].startswith("LAST "):
        raise SystemExit("engine map probe printed no RM_ENGINE_TYPE_LAST")
    last = int(lines[0].split()[1])
    pairs = [tuple(int(x) for x in line.split()) for line in lines[1:]]
    # the reference sizes its caps array NVGPU_ENGINE_CAPS_MASK_ARRAY_MAX = (RM_ENGINE_TYPE_LAST - 1) / 32 + 1;
    # nvdriver's StaticInfo::engine_caps and engine_caps_from_gmc_masks (gsp_gmc.rs) hold ENGINE_CAPS_WORDS
    words = (last - 1) // 32 + 1
    if words > ENGINE_CAPS_WORDS:
        raise SystemExit(f"RM_ENGINE_TYPE_LAST {last:#x} needs {words} caps words; nvdriver holds "
                         f"{ENGINE_CAPS_WORDS} (StaticInfo::engine_caps): widen it first")
    bad = [(g, r) for g, r in pairs if r >= last]
    if bad:
        raise SystemExit(f"engine map entries past RM_ENGINE_TYPE_LAST {last:#x}: {bad}")
    return pairs


def gmcapi_table(root: Path):
    rm = root.resolve() / "src/nvidia"  # gcc runs in rm: every path handed to it is absolute
    # every GMCAPI interface header of the release (each declares the parameter types of its commands; a release adds
    # headers with its commands, e.g. gmcapi_gr.h in 620), not a fixed list
    headers = sorted(h.name for h in (rm / "interface/gmcapi").glob("gmcapi_*.h") if h.name != "gmcapi_table.h")
    probe = "\n".join([
        "#include <stdatomic.h>", "#include <stdio.h>", '#include "nvtypes.h"', '#include "nvstatus.h"', '#include "core/gmcapi_impl.h"',
        '#include "rmgspseq.h"', *(f'#include "gmcapi/{h}"' for h in headers),
        "#define SZ(t) (sizeof(t) == sizeof(GMCAPI_NONE) ? 0ull : sizeof(t) == sizeof(GMCAPI_DYNAMIC) ? "
        "0xffffffffull : (unsigned long long)sizeof(t))",
        "#define ROW(local, id, sym, fn, in, out, flags, ...) "
        'printf("%u %d %s %llu %llu %u\\n", (unsigned)(id), local, #sym, SZ(in), SZ(out), (unsigned)(flags));',
        "#define GMCAPI_KERNEL(...) ROW(1, __VA_ARGS__)",
        "#define GMCAPI_PHYSICAL(...) ROW(0, __VA_ARGS__)",
        "int main(void) {", '#include "gmcapi/gmcapi_table.h"', "return 0; }", ""])
    inc = ["-I", str(rm / "arch/nvalloc/common/inc")]
    out = _compile_and_run_probe(rm, "tab", probe, "gmcapi table", inc)
    rows = []
    for line in out.splitlines():
        cid, local, sym, req, resp, flags = line.split()
        rows.append((int(cid), local == "1", sym, int(req), int(resp), int(flags)))
    return rows


SEQ_CALL = re.compile(r"\bNVKV_SET_SEQ(32|64)_([2-4])U\s*\(")


def seq_groups(root: Path):
    """The key groups the release's `_kgspEncodeSystemInfo` (kernel_gsp.c) sends as one multi-key sequence entry
    (`NVKV_SET_SEQ32_2U..4U`, `NVKV_SET_SEQ64_2U..4U`): (macro, [key names]). The macro encodes the values under the
    first key and the ones after it, so the keys must be consecutive (its NVKV_ASSERT); nvdriver's encoder relies on
    the same (`nvkv::Encoder::seq32` / `seq64` take the first key only)."""
    text = (root / "src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c").read_text(errors="replace")
    text = re.sub(r"/\*.*?\*/|//[^\n]*", "", text, flags=re.S)
    groups = []
    for m in SEQ_CALL.finditer(text):
        depth, i, args, cur = 1, m.end(), [], []
        while depth and i < len(text):
            c = text[i]
            if c in "([{":
                depth += 1
            elif c in ")]}":
                depth -= 1
            if depth == 1 and c == ",":
                args.append("".join(cur).strip())
                cur = []
            elif depth:
                cur.append(c)
            i += 1
        args.append("".join(cur).strip())
        count = int(m.group(2))
        # (ctx, index, key1, data1, key2, data2, ...)
        keys = [args[2 + 2 * k] for k in range(count)] if len(args) >= 2 + 2 * count else []
        if len(keys) != count or not all(re.fullmatch(r"\w+", k) for k in keys):
            raise SystemExit(f"NVKV_SET_SEQ{m.group(1)}_{count}U at offset {m.start()}: keys not parsed ({args[:8]})")
        # the macro prefixes a bare name (NVKV_PREFIX_KEY); a few calls already give the full NVGMC_SI_ name
        keys = [k[len("NVGMC_SI_"):] if k.startswith("NVGMC_SI_") else k for k in keys]
        groups.append((f"NVKV_SET_SEQ{m.group(1)}_{count}U", keys))
    return groups


def check_seq_groups(root: Path, si_keys) -> list:
    """The sequence groups whose keys are not consecutive in `si_keys` (as `collect(root, "si")` returns them):
    [(macro, [(name, id)])]; a key the release does not define is reported too."""
    ids = {name: value for name, kind, value, *_ in si_keys if kind == "value"}
    bad = []
    for macro, keys in seq_groups(root):
        got = [(k, ids.get(k)) for k in keys]
        pairs = zip(got, got[1:])  # noqa: B905 (Python 3.9)
        if any(v is None for _, v in got) or any(b[1] - a[1] != 1 for a, b in pairs):
            bad.append((macro, got))
    return bad


def extract(root: Path) -> dict:
    """Keys (`si`/`sc`: [name, "value"|"field", value or hi, lo or None, header]), the engine map and the
    GMCAPI table, as JSON-ready data."""
    return {
        "si": [list(k) for k in collect(root, "si")],
        "sc": [list(k) for k in collect(root, "sc")],
        "engine_map": [list(p) for p in engine_map(root)],
        "gmcapi": [{"id": cid, "kernel": local, "name": sym, "request_size": req, "response_size": resp,
                    "flags": flags} for cid, local, sym, req, resp, flags in gmcapi_table(root)],
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("OPEN_GPU_ROOT", ""))
    args = ap.parse_args()
    root = Path(args.root) if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print("need --root or OPEN_GPU_ROOT pointing at an open-gpu-kernel-modules checkout")
        return 2
    print(json.dumps(extract(root), indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
