#!/usr/bin/env python3
"""Record NVIDIA's NVKV encoder/decoder (615.71.09) as test vectors for src/nvidia/src/gpu/nvkv.rs.

Compiles `inc/libraries/nvkv/nvkv.h` and `src/libraries/nvkv/nvkv.c` of NVIDIA's open kernel modules at tag
615.71.09 (with the flags of the tree's own Makefile) into a small program that runs the script below: one
encoding of every helper, an encoding that overflows its limit, and decodes (full, early stop, truncated, invalid
opcode). The outputs become `src/nvidia/src/gpu/nvkv_vectors.rs`; `nvkv_tests.rs` replays the same script against
the Rust code. The script lives only here and is written into both the C program and the vectors file.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_nvkv.py          # write
    OPEN_GPU_ROOT=... python3 tools/oracle_gmc_nvkv.py --check                                         # compare
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import DEFINES, makefile_flags, tree_version  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
# the release whose tree is being read (set by main; the generated header names it)
TREE = {"version": ""}


def default_out(version: str) -> Path:
    """`src/nvidia/src/profile/v<release>/vectors/nvkv.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / "nvkv.rs"

# (op, index, key, values); values: list of ints, bytes, or (bytes, max_len) for string8
SCRIPT = [
    ("imm32", 0, 0x10, [0xDEADBEEF]),
    ("imm32", 0xFFF, 0xFFFF, [0]),
    ("imm32", 0x1234, 0x12345, [7]),          # index and key are masked to 12 and 16 bits
    ("seq32", 1, 0x20, [1, 2]),
    ("seq32", 0, 0x30, [0xA, 0xB, 0xC]),
    ("seq32", 2, 0x40, [0x11111111, 0x22222222, 0x33333333, 0x44444444]),
    ("seq64", 0, 0x50, [0x0123456789ABCDEF]),
    ("seq64", 3, 0x60, [1, 2]),
    ("seq64", 0, 0x70, [5, 6, 7]),
    ("seq64", 0, 0x80, [0xFFFFFFFFFFFFFFFF, 0, 1, 2]),
    ("array64", 0, 0x90, []),
    ("array64", 1, 0x91, [42]),
    ("array64", 0, 0x92, [1, 2, 3]),
    ("array32", 0, 0xA0, []),
    ("array32", 0, 0xA1, [0xCAFEBABE]),
    ("array32", 0, 0xA2, [1, 2]),
    ("array32", 5, 0xA3, [1, 2, 3]),
    ("array8", 0, 0xB0, b""),
    ("array8", 0, 0xB1, b"\x7f"),
    ("array8", 0, 0xB2, b"1234567"),
    ("array8", 0, 0xB3, b"12345678"),
    ("array8", 0, 0xB4, b"123456789"),
    ("string8", 0, 0xC0, (b"GPU\0\0\0\0\0\0\0\0\0\0\0\0\0", 16)),
    ("string8", 0, 0xC1, (b"\0\0\0\0", 4)),
    ("string8", 0, 0xC2, (b"ABCDEFGH", 8)),       # no NUL within max_len: 8 bytes + the NUL that is always sent
    ("string8", 0, 0xC3, (b"AB\0CD", 5)),
    ("string8", 0, 0xC4, (b"ABCDEFGHIJ", 4)),     # max_len cuts the string
    ("data", 0, 0, [0x0123456789ABCDEF]),
]
# An encoding into a 5-word buffer pre-filled with 0xa5: what fits is written, the rest only advances the index.
OVERFLOW_SCRIPT = [
    ("imm32", 0, 0x1, [9]),
    ("seq64", 0, 0x2, [10, 11]),
    ("array8", 0, 0x4, b"123456789"),
    ("imm32", 0, 0x5, [12]),
]
OVERFLOW_LIMIT = 5
STOP_AFTER = 5  # handler calls before the early-stop decode returns false
TRUNCATED = [(2 << 28) | (3 << 32) | 0x77, 1, 2]       # SEQ64 of 3 values with only 2 words after it
INVALID = [(5 << 32) | 0x11, (6 << 28) | 0x12]          # IMM32, then opcode 6


def c_bytes(b: bytes) -> str:
    return "{" + ",".join(str(x) for x in b) + "}" if b else "{0}"


def c_call(op, index, key, values, ctx="&c"):
    if op == "imm32":
        return f"nvkvSetImm32({ctx}, {index}u, {key}u, {values[0]}u);"
    if op == "seq32":
        v = list(values) + [0] * (4 - len(values))
        if len(values) == 2:
            return f"nvkvSetSeq32_2U({ctx}, {index}u, {key}u, {v[0]}u, {v[1]}u, 2);"
        return f"nvkvSetSeq32_4U({ctx}, {index}u, {key}u, {v[0]}u, {v[1]}u, {v[2]}u, {v[3]}u, {len(values)});"
    if op == "seq64":
        args = ", ".join(f"{x}ull" for x in values)
        return f"nvkvSetSeq64_{len(values)}U({ctx}, {index}u, {key}u, {args});"
    if op in ("array64", "array32"):
        ty = "NvU64" if op == "array64" else "NvU32"
        arr = "{" + ",".join(f"{x}ull" for x in values) + "}" if values else "{0}"
        fn = "nvkvSetArray64" if op == "array64" else "nvkvSetArray32"
        return f"{{ static const {ty} a[] = {arr}; {fn}({ctx}, {index}u, {key}u, a, {len(values)}); }}"
    if op == "array8":
        return f"{{ static const NvU8 a[] = {c_bytes(values)}; nvkvSetArray8({ctx}, {index}u, {key}u, a, {len(values)}); }}"
    if op == "string8":
        s, max_len = values
        return f"{{ static const NvU8 a[] = {c_bytes(s)}; nvkvSetString8({ctx}, {index}u, {key}u, a, {max_len}); }}"
    if op == "data":
        return f"nvkvSetData({ctx}, {values[0]}ull);"
    raise ValueError(op)


C_MAIN = r"""
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include "nvtypes.h"
#include "nvport/nvport.h"
#include "nvkv/nvkv.h"

static unsigned stopAfter;
static unsigned calls;
static NvBool handler(const NvU64 index, const NvU64 key, const NVKVValue *v, void *ctx)
{
    (void)ctx;
    unsigned i;
    printf("item %llu %llu %llu %u %u", (unsigned long long)v->decodeIndex, (unsigned long long)index,
           (unsigned long long)key, v->valueType, v->valueCount);
    for (i = 0; i < v->valueCount; i++) {
        if (v->valueType == NVKV_VALUE_TYPE_U8) printf(" %u", v->valueData.pU8[i]);
        else if (v->valueType == NVKV_VALUE_TYPE_U32) printf(" %u", v->valueData.pU32[i]);
        else printf(" %llu", (unsigned long long)v->valueData.pU64[i]);
    }
    printf("\n");
    calls++;
    return (stopAfter == 0 || calls < stopAfter) ? NV_TRUE : NV_FALSE;
}

static void decode(const char *name, const NvU64 *kv, NvU32 n, unsigned stop)
{
    NV_STATUS st;
    stopAfter = stop;
    calls = 0;
    printf("decode %s\n", name);
    st = nvkvDecode(handler, kv, n, NULL);
    printf("status %s 0x%x\n", name, st);
}

int main(void)
{
    static NvU64 buf[256];
    static NvU64 small[OVERFLOW_LIMIT];
    NVKVContext c;
    NvU64 n, i;

    c = nvkvBegin(buf, 0, 256);
@@ENCODE@@
    n = nvkvEnd(&c);
    printf("encoded %llu\n", (unsigned long long)n);
    for (i = 0; i < n; i++) printf("w %llu\n", (unsigned long long)buf[i]);

    memset(small, 0xa5, sizeof(small));
    c = nvkvBegin(small, 0, OVERFLOW_LIMIT);
@@OVERFLOW_OPS@@
    printf("overflow %llu\n", (unsigned long long)nvkvEnd(&c));
    for (i = 0; i < OVERFLOW_LIMIT; i++) printf("o %llu\n", (unsigned long long)small[i]);

    decode("full", buf, (NvU32)n, 0);
    decode("stop", buf, (NvU32)n, STOP_AFTER);
    {
        static const NvU64 t[] = @@TRUNCATED@@;
        decode("truncated", t, sizeof(t) / sizeof(t[0]), 0);
    }
    {
        static const NvU64 t[] = @@INVALID@@;
        decode("invalid", t, sizeof(t) / sizeof(t[0]), 0);
    }
    return 0;
}
"""

# portMemCopy/portMemSet/portStringLengthSafe/NV_PRINTF/NV_ASSERT land in nvport and the RM print path;
# small definitions with the same semantics keep the probe self-contained.
C_STUBS = r"""
#include <stdarg.h>
#include <string.h>
#include <stddef.h>
void *portMemCopy(void *d, size_t dl, const void *s, size_t sl) { (void)dl; return memcpy(d, s, sl); }
void *portMemSet(void *d, unsigned char v, size_t l) { return memset(d, v, l); }
size_t portStringLengthSafe(const char *s, size_t max) { size_t i = 0; while (i < max && s[i]) i++; return i; }
int nvDbgBreakpointEnabled(void) { return 0; }
void nvDbg_Printf(const char *f, int l, const char *fn, int lvl, const char *fmt, ...) { (void)f; (void)l; (void)fn; (void)lvl; (void)fmt; }
void nvDbg_PrintMsg(const char *fmt, ...) { (void)fmt; }
void nvDbgDumpBufferBytes(void *p, unsigned n) { (void)p; (void)n; }
void nvAssertFailed(void) {}
void nvAssertFailedNoLog(void) {}
void nvAssertOkFailed(unsigned s) { (void)s; }
void nvAssertOkFailedNoLog(unsigned s) { (void)s; }
void nvAssertFailedBacktrace(void) {}
void nvErrorLog_va(void *p, unsigned n, const char *fmt, ...) { (void)p; (void)n; (void)fmt; }
"""


def build_c(script, overflow):
    enc = "\n".join("    " + c_call(*op) for op in script)
    ovf = "\n".join("    " + c_call(*op) for op in overflow)
    src = C_MAIN.replace("@@ENCODE@@", enc).replace("@@OVERFLOW_OPS@@", ovf)
    src = src.replace("OVERFLOW_LIMIT", str(OVERFLOW_LIMIT)).replace("STOP_AFTER", str(STOP_AFTER))
    for name, words in (("@@TRUNCATED@@", TRUNCATED), ("@@INVALID@@", INVALID)):
        src = src.replace(name, "{" + ", ".join(f"{w}ull" for w in words) + "}")
    return src


COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def run_reference(root: Path) -> str:
    rm = root / "src" / "nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        main_c = Path(tmp) / "nvkv_ref.c"
        stubs_c = Path(tmp) / "stubs.c"
        exe = Path(tmp) / "nvkv_ref"
        main_c.write_text(build_c(SCRIPT, OVERFLOW_SCRIPT))
        stubs_c.write_text(C_STUBS)
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm)]
        objs = []
        for i, src in enumerate([main_c, rm / "src/libraries/nvkv/nvkv.c"]):
            obj = Path(tmp) / f"o{i}.o"
            pre = ["-include", "stdatomic.h"]
            r = subprocess.run(
                ["gcc", *flags, *pre, "-c", str(src), "-o", str(obj)],
                cwd=rm,
                capture_output=True,
                text=True,
                check=False,
                timeout=COMPILE_TIMEOUT,
            )
            if r.returncode != 0:
                sys.stderr.write(r.stderr[-4000:])
                raise SystemExit(f"compile failed: {src}")
            objs.append(str(obj))
        r = subprocess.run(
            ["gcc", *objs, str(stubs_c), "-o", str(exe)],
            capture_output=True,
            text=True,
            check=False,
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-4000:])
            raise SystemExit("link failed")
        return subprocess.run(
            [str(exe)],
            capture_output=True,
            text=True,
            check=True,
            timeout=PROBE_TIMEOUT,
        ).stdout


def rust_op(op, index, key, values):
    if op == "string8":
        s, max_len = values
        return f"Op::String8 {{ index: {index:#x}, key: {key:#x}, s: &{list(s)}, max_len: {max_len} }}"
    if op == "array8":
        return f"Op::Array8 {{ index: {index:#x}, key: {key:#x}, v: &{list(values)} }}"
    if op == "data":
        return f"Op::Data({values[0]:#x})"
    name = {"imm32": "Imm32", "seq32": "Seq32", "seq64": "Seq64", "array64": "Array64", "array32": "Array32"}[op]
    if op == "imm32":
        return f"Op::Imm32 {{ index: {index:#x}, key: {key:#x}, v: {values[0]:#x} }}"
    vals = ", ".join(f"{x:#x}" for x in values)
    return f"Op::{name} {{ index: {index:#x}, key: {key:#x}, v: &[{vals}] }}"


def render(out: str) -> str:
    words, overflow, decodes = [], [], {}
    encoded = overflow_index = None
    current = None
    for line in out.splitlines():
        parts = line.split()
        if parts[0] == "encoded":
            encoded = int(parts[1])
        elif parts[0] == "w":
            words.append(int(parts[1]))
        elif parts[0] == "overflow":
            overflow_index = int(parts[1])
        elif parts[0] == "o":
            overflow.append(int(parts[1]))
        elif parts[0] == "decode":
            current = parts[1]
            decodes[current] = {"items": [], "status": None}
        elif parts[0] == "item":
            nums = [int(x) for x in parts[1:]]
            decodes[current]["items"].append(nums)
        elif parts[0] == "status":
            decodes[parts[1]]["status"] = int(parts[2], 16)
    assert encoded == len(words)
    lines = [
        f"// Generated by tools/oracle_gmc_nvkv.py from NVIDIA open-gpu-kernel-modules {TREE['version']} "
        "(nvkv.h, nvkv.c); do not edit.",
        "#[rustfmt::skip]",
        "pub(super) const SCRIPT: &[Op] = &[",
        *[f"    {rust_op(*op)}," for op in SCRIPT],
        "];",
        "#[rustfmt::skip]",
        "pub(super) const OVERFLOW_SCRIPT: &[Op] = &[",
        *[f"    {rust_op(*op)}," for op in OVERFLOW_SCRIPT],
        "];",
        f"pub(super) const OVERFLOW_LIMIT: usize = {OVERFLOW_LIMIT};",
        f"pub(super) const STOP_AFTER: usize = {STOP_AFTER};",
        "pub(super) const TRUNCATED: &[u64] = &[" + ", ".join(f"{w:#x}" for w in TRUNCATED) + "];",
        "pub(super) const INVALID: &[u64] = &[" + ", ".join(f"{w:#x}" for w in INVALID) + "];",
        "#[rustfmt::skip]",
        "pub(super) const ENCODED: &[u64] = &[" + ", ".join(f"{w:#x}" for w in words) + "];",
        f"pub(super) const OVERFLOW_INDEX: u64 = {overflow_index};",
        "#[rustfmt::skip]",
        "pub(super) const OVERFLOW_WORDS: &[u64] = &[" + ", ".join(f"{w:#x}" for w in overflow) + "];",
        "/// (decode_index, index, key, value_type (0 = u8, 2 = u32, 3 = u64), count, values...)",
    ]
    for name, d in decodes.items():
        ident = name.upper()
        lines.append("#[rustfmt::skip]")
        lines.append(f"pub(super) const DECODE_{ident}: &[&[u64]] = &[")
        lines += [f"    &[{', '.join(str(x) for x in item)}]," for item in d["items"]]
        lines.append("];")
        lines.append(f"pub(super) const DECODE_{ident}_STATUS: u32 = {d['status']:#x};")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", default=os.environ.get("OPEN_GPU_ROOT", ""))
    ap.add_argument("--check", action="store_true", help="compare with the committed vectors instead of writing")
    ap.add_argument("--out", help="vectors file (default: the release\'s profile vectors directory)")
    args = ap.parse_args()
    root = Path(args.root).resolve() if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print("need --root or OPEN_GPU_ROOT pointing at an open-gpu-kernel-modules checkout")
        return 2
    TREE["version"] = tree_version(root)
    out = Path(args.out) if args.out else default_out(TREE["version"])
    text = render(run_reference(root))
    if args.check:
        same = out.is_file() and out.read_text() == text
        print("nvkv vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
