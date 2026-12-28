#!/usr/bin/env python3
"""Record NVIDIA's 615.71.09 GSP message queue library (`msgq.c`) on a two-ended scenario for msgq615.rs.

`src/nvidia/src/libraries/msgq/msgq.c` of NVIDIA's open kernel modules at tag 615.71.09 is compiled with the
tree's own flags; `osGpuReadReg032` / `osGpuWriteReg032` are a register file that logs every access. Two queue
handles (`cpu`, `gsp`) run the script below over two backing stores: creation and linking (including every
error code), filling a ring until it is full, wrap-around, consuming, and the register-reset recovery of
`msgqTxGetFreeSpace` / `msgqRxGetReadAvailable`. Every call's result and every register access is written, in
order, to `src/nvidia/src/gpu/msgq615_vectors.rs`; `msgq615_tests.rs` runs the same script on the Rust code and
must produce the identical trace.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_msgq.py [--check]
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
    """`src/nvidia/src/profile/v<release>/vectors/msgq.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / "msgq.rs"
CQH, CQT, MQH, MQT = 0x110C00, 0x110C04, 0x110C80, 0x110C84
SIZE, MSG = 112, 16          # entryOff 32 (entryAlign 3) -> 5 entries

# (op, endpoint, args...); endpoints 0 = cpu (backing store A), 1 = gsp (backing store B)
SCRIPT = [
    ("rx_link", 0, SIZE, MSG, MQH, MQT),          # -4: tx not created yet
    ("tx_create", 0, SIZE, MSG, 2, 3, CQH, CQT),  # -1: hdrAlign below 3
    ("tx_create", 0, SIZE, MSG, 4, 13, CQH, CQT), # -1: entryAlign above 12
    ("tx_create", 0, SIZE, 8, 4, 3, CQH, CQT),    # -1: msgSize below 16
    ("tx_create", 0, 40, MSG, 4, 3, CQH, CQT),    # -1: no room for one entry
    ("tx_create", 0, SIZE, MSG, 4, 3, CQH, CQT),
    ("tx_create", 0, SIZE, MSG, 4, 3, CQH, CQT),  # -1: already linked
    ("tx_create", 1, SIZE, MSG, 4, 3, MQH, MQT),
    ("rx_link", 0, 128, MSG, MQH, MQT),           # -6/-7: size mismatch
    ("rx_link", 0, SIZE, 32, MQH, MQT),           # -8
    ("rx_link", 0, SIZE, 8, MQH, MQT),            # -2
    ("rx_link", 0, 8, MSG, MQH, MQT),             # -3
    ("poke16", 1, 0, 1),                          # their versionMajor = 1
    ("rx_link", 0, SIZE, MSG, MQH, MQT),          # -9
    ("poke16", 1, 0, 2),
    ("poke32", 1, 12, 4),                         # their msgCount = 4
    ("rx_link", 0, SIZE, MSG, MQH, MQT),          # -10
    ("poke32", 1, 12, 5),
    ("rx_link", 0, SIZE, MSG, MQH, MQT),
    ("rx_link", 0, SIZE, MSG, MQH, MQT),          # -1: already linked
    ("rx_link", 1, SIZE, MSG, CQH, CQT),
    ("free", 0), ("pending", 0),
    *[("wbuf", 0, n) for n in range(6)],
    ("submit", 0, 3),
    ("avail", 1), *[("rbuf", 1, n) for n in range(4)],
    ("consume", 1, 2),
    ("free", 0), *[("wbuf", 0, n) for n in range(5)],
    ("submit", 0, 4),                             # wraps the ring
    ("wbuf", 0, 0), ("submit", 0, 1), ("pending", 0),
    ("avail", 1), ("rbuf", 1, 4), ("consume", 1, 5), ("consume", 1, 1), ("avail", 1),
    ("free", 0), ("pending", 0),
    # a full ring, then the peer's tail register reads 0 (reset during suspend/resume)
    ("submit", 0, 5), ("avail", 1), ("consume", 1, 5), ("setreg", CQT, 0), ("free", 0),
    ("submit", 0, 2), ("setreg", CQT, 0), ("free", 0), ("pending", 0),
    # the sender's head register reads 0 while the receiver has caught up / is behind
    ("avail", 1), ("consume", 1, 2), ("setreg", CQH, 0), ("avail", 1), ("rbuf", 1, 0),
    ("setreg", CQH, 14), ("avail", 1), ("consume", 1, 1),
    # the status direction (gsp -> cpu)
    ("submit", 1, 5), ("submit", 1, 1), ("avail", 0), ("rbuf", 0, 2), ("consume", 0, 3), ("free", 1),
    ("wbuf", 1, 2), ("wbuf", 1, 3),
]

C_TEMPLATE = r"""
#include <stdio.h>
#include <string.h>
#include "nvtypes.h"
#include "msgq/msgq.h"
#include "msgq/msgq_priv.h"

static NvU32 regs[0x100];
static unsigned idx(NvU32 a) { return (a - 0x110C00) / 4; }
NvU32 osGpuReadReg032(OBJGPU *g, NvU32 a) { (void)g; printf("R %u %u\n", a, regs[idx(a)]); return regs[idx(a)]; }
void osGpuWriteReg032(OBJGPU *g, NvU32 a, NvV32 v) { (void)g; printf("W %u %u\n", a, (unsigned)v); regs[idx(a)] = v; }

static NvU64 store[2][32];                    /* 8-byte aligned backing stores */
static NvU8 meta[2][4096];

int main(void)
{
    msgqHandle q[2];
    NvU8 *base[2] = { (NvU8 *)store[0], (NvU8 *)store[1] };
    msgqInit(&q[0], meta[0]);
    msgqInit(&q[1], meta[1]);
@@SCRIPT@@
    return 0;
}
"""


def c_step(step):
    op, *a = step
    if op == "tx_create":
        ep, size, msg, ha, ea, rh, rt = a
        return (f'printf("tx_create -> %d\\n", msgqTxCreate(q[{ep}], base[{ep}], {size}, {msg}, {ha}, {ea}, '
                f'NULL, {rh}, {rt}));')
    if op == "rx_link":
        ep, size, msg, rh, rt = a
        return f'printf("rx_link -> %d\\n", msgqRxLink(q[{ep}], base[{1 - ep}], {size}, {msg}, {rh}, {rt}));'
    if op in ("free", "pending", "avail"):
        fn = {"free": "msgqTxGetFreeSpace", "pending": "msgqTxGetPending", "avail": "msgqRxGetReadAvailable"}[op]
        return f'printf("{op} -> %u\\n", {fn}(q[{a[0]}]));'
    if op in ("wbuf", "rbuf"):
        ep, n = a
        fn, b = ("msgqTxGetWriteBuffer", ep) if op == "wbuf" else ("msgqRxGetReadBuffer", 1 - ep)
        return (f'{{ const NvU8 *p = (const NvU8 *){fn}(q[{ep}], {n}); '
                f'if (p) printf("{op} -> %d\\n", (int)(p - base[{b}])); else printf("{op} -> null\\n"); }}')
    if op in ("submit", "consume"):
        fn = "msgqTxSubmitBuffers" if op == "submit" else "msgqRxMarkConsumed"
        return f'printf("{op} -> %d\\n", {fn}(q[{a[0]}], {a[1]}));'
    if op == "setreg":
        return f"regs[idx({a[0]})] = {a[1]};"
    if op == "poke16":
        return f"*(NvU16 *)(base[{a[0]}] + {a[1]}) = {a[2]};"
    if op == "poke32":
        return f"*(NvU32 *)(base[{a[0]}] + {a[1]}) = {a[2]};"
    raise ValueError(op)


COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def run(root: Path) -> str:
    rm = root / "src/nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        main_c, exe = Path(tmp) / "msgq_ref.c", Path(tmp) / "msgq_ref"
        main_c.write_text(C_TEMPLATE.replace("@@SCRIPT@@", "\n".join("    " + c_step(s) for s in SCRIPT)))
        stubs = Path(tmp) / "stubs.c"
        stubs.write_text("#include <string.h>\n#include <stddef.h>\n"
                         "void *portMemCopy(void *d, size_t dl, const void *s, size_t sl) "
                         "{ (void)dl; return memcpy(d, s, sl); }\n"
                         "void *portMemSet(void *d, unsigned char v, size_t l) { return memset(d, v, l); }\n")
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm)]
        objs = []
        for i, src in enumerate([main_c, rm / "src/libraries/msgq/msgq.c"]):
            obj = Path(tmp) / f"o{i}.o"
            r = subprocess.run(
                ["gcc", *flags, "-include", "stdatomic.h", "-c", str(src), "-o", str(obj)],
                cwd=rm,
                capture_output=True,
                text=True,
                check=False,
                timeout=COMPILE_TIMEOUT,
            )
            if r.returncode != 0:
                sys.stderr.write(r.stderr[-6000:])
                raise SystemExit(f"compile failed: {src}")
            objs.append(str(obj))
        r = subprocess.run(
            ["gcc", *objs, str(stubs), "-o", str(exe)],
            capture_output=True,
            text=True,
            check=False,
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-6000:])
            raise SystemExit("link failed")
        return subprocess.run(
            [str(exe)],
            capture_output=True,
            text=True,
            check=True,
            timeout=PROBE_TIMEOUT,
        ).stdout


def rust_step(step):
    op, *a = step
    if op == "tx_create":
        return f"Step::TxCreate {{ ep: {a[0]}, size: {a[1]}, msg: {a[2]}, hdr_align: {a[3]}, entry_align: {a[4]}, head: {a[5]:#x}, tail: {a[6]:#x} }}"
    if op == "rx_link":
        return f"Step::RxLink {{ ep: {a[0]}, size: {a[1]}, msg: {a[2]}, head: {a[3]:#x}, tail: {a[4]:#x} }}"
    if op in ("free", "pending", "avail"):
        return f"Step::{op.capitalize()}({a[0]})"
    if op in ("wbuf", "rbuf", "submit", "consume"):
        return f"Step::{op.capitalize()}({a[0]}, {a[1]})"
    if op == "setreg":
        return f"Step::SetReg({a[0]:#x}, {a[1]})"
    if op == "poke16":
        return f"Step::Poke16({a[0]}, {a[1]}, {a[2]})"
    if op == "poke32":
        return f"Step::Poke32({a[0]}, {a[1]}, {a[2]})"
    raise ValueError(op)


def render(trace: str) -> str:
    lines = [
        f"// Generated by tools/oracle_gmc_msgq.py from NVIDIA open-gpu-kernel-modules {TREE['version']} "
        "(src/libraries/msgq/msgq.c); do not edit.",
        "#[rustfmt::skip]",
        "pub(super) const SCRIPT: &[Step] = &[",
        *[f"    {rust_step(s)}," for s in SCRIPT],
        "];",
        "/// Results and register accesses (`R reg value`, `W reg value`) in order.",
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
    args = ap.parse_args()
    root = Path(args.root).resolve() if args.root else None
    if root is None or not (root / "version.mk").is_file():
        print("need --root or OPEN_GPU_ROOT pointing at an open-gpu-kernel-modules checkout")
        return 2
    TREE["version"] = tree_version(root)
    out = Path(args.out) if args.out else default_out(TREE["version"])
    text = render(run(root))
    if args.check:
        same = out.is_file() and out.read_text() == text
        print("msgq vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
