#!/usr/bin/env python3
"""Record NVIDIA's 615.71.09 GSP queue element framing (`GspMsgQueueSendCommand`, `GspMsgQueueReceiveStatus`).

Both functions are cut out of `src/nvidia/src/kernel/gpu/gsp/message_queue_cpu.c` of NVIDIA's open kernel modules
at tag 615.71.09, together with the `GSP_MSG_QUEUE_ELEMENT` / `MESSAGE_QUEUE_INFO` definitions of
`message_queue_priv.h`, and compiled with the tree's own flags against the real `msgq.c` and `mctp_format.h`.
Confidential Computing stays off (`bEncryptionEnabled = NV_FALSE`, the path GeForce boards take); its hooks are
stubs that abort if reached. `gpuCheckTimeout` gives each send a scripted number of "keep waiting" answers
before it reports the timeout, and logs each call as `T`.

The CPU end owns a 6-entry command queue (backing store A) and links the 24-entry status queue (store B); the
GSP end is the opposite. The script sends records of every size class (one element, exactly one element, two
elements, the maximum, one byte over the maximum), fills the command queue until a send times out, wraps both
rings, and posts status records with every header defect `GspMsgQueueReceiveStatus` checks: a bad size, MCTP
version, vendor or magic, already-seen (`SEEN`) records including more than the 16 it skips, and a record whose
second element is not there yet. Every result, register access, `T`, element read by the GSP end and a hash of
both stores after each step go to `src/nvidia/src/gpu/msgq615_elem_vectors.rs`; `msgq615_tests.rs` replays the
script on `msgq615.rs` and must produce the identical trace.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_msgq_elem.py [--check]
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
from oracle_gmc_static_info import extract, function  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
# the release whose tree is being read (set by main; the generated header names it)
TREE = {"version": ""}


def default_out(version: str) -> Path:
    """`src/nvidia/src/profile/v<release>/vectors/msgq_elem.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / "msgq_elem.rs"
CQH, CQT, MQH, MQT = 0x110C00, 0x110C04, 0x110C80, 0x110C84
CMD_SIZE, STAT_SIZE = 0x7000, 0x19000     # header page + 6 / 24 entries of 4 KiB
MAGIC, SEEN = 0x4D435450, 0x5345454E
MCTP_OK = 0xC0000001                       # SOM | EOM | version 1


def nvdm(t, vendor=0x10DE):
    return 0x7E | (vendor << 8) | (t << 24)


def post(t, size, seed, submit=None, magic=MAGIC, mctp=MCTP_OK, vendor=0x10DE, total=None):
    """GSP writes a status record of `size` payload bytes; `submit` elements are published (default: all)."""
    total = 0x18 + size if total is None else total
    n = max(1, -(-total // 0x1000))
    return ("post", magic, total, mctp, nvdm(t, vendor), size, seed, n if submit is None else submit)


# ("send", nvdm type, payload size, seed, timeout budget) | ("take", n) | ("recv",) | post(...)
SCRIPT = [
    ("recv",),                                        # empty -> NV_WARN_NOTHING_TO_DO
    ("send", 0x10, 100, 1, 0), ("take", 1),
    ("send", 0x55, 0x1000 - 0x18, 2, 0), ("take", 1), # exactly one element
    ("send", 0x10, 0x1000 - 0x17, 3, 0), ("take", 2), # one byte into the second element
    ("send", 0x10, 0x10000 - 0x17, 4, 0),             # one byte over queueElementSizeMax
    ("send", 0x10, 0x10000 - 0x18, 5, 2),             # 16 elements never fit a 6-entry ring -> busy
    ("send", 0x10, 0x2000, 6, 0),                     # 3 elements, not taken
    ("send", 0x10, 0x1800, 7, 3),                     # 2 more elements: the ring holds 5 -> fits
    ("send", 0x10, 10, 8, 0),                         # the sixth entry
    ("send", 0x10, 10, 9, 1),                         # full -> busy after one more wait
    ("take", 3), ("take", 2), ("take", 1),
    ("send", 0x10, 0x3000, 10, 0), ("take", 4),        # wraps the command ring
    post(0x55, 40, 10), ("recv",), ("recv",),
    post(0x10, 0x1000, 11), ("recv",),               # two elements
    post(0x10, 8, 12, magic=SEEN), post(0x55, 16, 13), ("recv",),  # skips the stale record
    post(0x10, 8, 14, magic=SEEN), ("recv",),         # stale, then nothing -> NOTHING_TO_DO
    post(0x10, 0x1000, 50, magic=SEEN), post(0x55, 8, 51), ("recv",),  # a stale two-element record
    post(0x10, 0, 15, total=0x10), ("recv",),         # mctpPayloadSize below the header
    post(0x10, 0, 16, total=0x10001, submit=1), ("recv",),  # above queueElementSizeMax
    post(0x10, 4, 17, mctp=0xC0000002), ("recv",),    # MCTP version 2
    post(0x10, 4, 18, vendor=0x1647), ("recv",),      # IANA vendor id
    post(0x10, 4, 19, magic=0x41414141), ("recv",),   # bad magic
    *[post(0x10, 4, 20 + i, magic=SEEN) for i in range(18)], post(0x55, 4, 40),
    ("recv",),                                        # 16 skipped, the 17th gives up
    ("recv",),                                        # the 18th is skipped, then the good one
    post(0x10, 0x2000, 41, submit=2), ("recv",),      # the third element is not published yet
    ("recv",),
]

HARNESS = r"""
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "nvtypes.h"
#include "nvmisc.h"
#include "nvstatus.h"
#include "msgq/msgq.h"
#include "mctp_format.h"

typedef struct rpc_message_header_v rpc_message_header_v;
typedef struct { NvU8 opaque; } RMTIMEOUT;
typedef struct { void *pRpcCcslCtx; } ConfidentialCompute;
#define GPU_TIMEOUT_FLAGS_BYPASS_JOURNAL_LOG 0
#define GPU_GET_CONF_COMPUTE(g) ((ConfidentialCompute *)abort_ptr())
#define NV_PRINTF(...) do { } while (0)
#define NV_PRINTF_COND(...) do { } while (0)
static void *abort_ptr(void) { abort(); return 0; }
static NV_STATUS gspMsgQueueCCEncrypt() { abort(); }
static NV_STATUS gspMsgQueueCCDecrypt() { abort(); }
static void confComputeSetErrorState() { abort(); }
static void portAtomicMemoryFenceFull(void) {}
static void portAtomicMemoryFenceStore(void) {}
static void osSpinLoop(void) {}
void *portMemCopy(void *d, NvLength dl, const void *s, NvLength sl);

static int budget;
static void gpuSetTimeout(OBJGPU *g, NvU64 us, RMTIMEOUT *t, NvU32 f) { (void)g; (void)us; (void)t; (void)f; }
static NV_STATUS gpuCheckTimeout(OBJGPU *g, RMTIMEOUT *t) { (void)g; (void)t; printf("T\n"); return budget-- > 0 ? NV_OK : NV_ERR_TIMEOUT; }

static NvU32 regs[0x100];
static unsigned idx(NvU32 a) { return (a - 0x110C00) / 4; }
NvU32 osGpuReadReg032(OBJGPU *g, NvU32 a) { (void)g; printf("R %u %u\n", a, regs[idx(a)]); return regs[idx(a)]; }
void osGpuWriteReg032(OBJGPU *g, NvU32 a, NvV32 v) { (void)g; printf("W %u %u\n", a, (unsigned)v); regs[idx(a)] = v; }

@@DEFS@@

@@FUNCS@@

static NvU64 storeA[@@CMD@@ / 8], storeB[@@STAT@@ / 8], staging[0x10000 / 8], gspBuf[0x10000 / 8];
static NvU8 meta[2][4096];

static NvU64 fnv(const void *p, NvU32 n)
{
    const NvU8 *b = p; NvU64 h = 0xcbf29ce484222325ull; NvU32 i;
    for (i = 0; i < n; i++) { h ^= b[i]; h *= 0x100000001b3ull; }
    return h;
}
static void fill(NvU8 *p, NvU32 n, NvU32 seed) { NvU32 i; for (i = 0; i < n; i++) p[i] = (NvU8)(seed * 31 + i * 7); }
static void stores(void) { printf("A %llu B %llu\n", (unsigned long long)fnv(storeA, sizeof(storeA)), (unsigned long long)fnv(storeB, sizeof(storeB))); }

int main(void)
{
    msgqHandle cpu, gsp;
    MESSAGE_QUEUE_INFO mqi;
    NvU8 *A = (NvU8 *)storeA, *B = (NvU8 *)storeB, *S = (NvU8 *)staging, *G = (NvU8 *)gspBuf;
    msgqInit(&cpu, meta[0]);
    msgqInit(&gsp, meta[1]);
    /* one call per statement: argument evaluation order is unspecified */
    printf("setup %d\n", msgqTxCreate(cpu, A, @@CMD@@, 0x1000, 4, 12, NULL, @@CQH@@, @@CQT@@));
    printf("setup %d\n", msgqTxCreate(gsp, B, @@STAT@@, 0x1000, 4, 12, NULL, @@MQH@@, @@MQT@@));
    printf("setup %d\n", msgqRxLink(cpu, B, @@STAT@@, 0x1000, @@MQH@@, @@MQT@@));
    printf("setup %d\n", msgqRxLink(gsp, A, @@CMD@@, 0x1000, @@CQH@@, @@CQT@@));
    memset(&mqi, 0, sizeof(mqi));
    mqi.queueElementHdrSize = GSP_MSG_QUEUE_ELEMENT_SIZE_NO_ENCRYPTION;
    mqi.queueElementSizeMin = 0x1000;
    mqi.queueElementSizeMax = 0x10000;
    mqi.pCmdQueueElement = (GSP_MSG_QUEUE_ELEMENT *)staging;
    mqi.hQueue = cpu;
    printf("hdr %u\n", (unsigned)mqi.queueElementHdrSize);
@@STEPS@@
    return 0;
}
"""


def c_step(step):
    op, *a = step
    if op == "send":
        t, size, seed, b = a
        return (f"memset(S, 0xa5, 0x10000); fill(S + 0x18, {size} > 0xffe8 ? 0xffe8 : {size}, {seed}); budget = {b}; "
                f'printf("send -> %u\\n", (unsigned)GspMsgQueueSendCommand(&mqi, NULL, {t}, {size})); stores();')
    if op == "take":
        (n,) = a
        return (f"{{ NvU32 i; for (i = 0; i < {n}; i++) {{ const void *p = msgqRxGetReadBuffer(gsp, i); "
                f'if (p) printf("E %llu\\n", (unsigned long long)fnv(p, 0x1000)); else printf("E null\\n"); }} '
                f'printf("take -> %d\\n", msgqRxMarkConsumed(gsp, {n})); stores(); }}')
    if op == "recv":
        return ("{ NvU32 t = 0xffffffff; NV_STATUS st; memset(S, 0xa5, 0x10000); "
                "st = GspMsgQueueReceiveStatus(&mqi, NULL, &t); "
                'printf("recv -> %u %u %llu\\n", (unsigned)st, st == NV_OK ? t : 0xffffffffu, '
                "(unsigned long long)fnv(S, 0x10000)); stores(); }")
    if op == "post":
        magic, total, mctp, nvdm_hdr, size, seed, submit = a
        return ("{ NvU32 i; NvU32 *w = (NvU32 *)G; memset(G, 0, 0x10000); "
                f"fill(G, 0x10000, {seed}); w[0] = {magic:#x}u; w[1] = {total:#x}u; w[2] = {mctp:#x}u; "
                f"w[3] = {nvdm_hdr:#x}u; w[4] = {size}u; w[5] = 0; "
                f"for (i = 0; i < {submit}; i++) {{ void *p = msgqTxGetWriteBuffer(gsp, i); "
                'if (!p) { printf("post: full\\n"); break; } portMemCopy(p, 0x1000, G + i * 0x1000, 0x1000); } '
                f'printf("post -> %d\\n", msgqTxSubmitBuffers(gsp, {submit})); stores(); }}')
    raise ValueError(op)


def harness(root: Path) -> str:
    rm = root / "src/nvidia"
    priv = (rm / "inc/kernel/gpu/gsp/message_queue_priv.h").read_text()
    mq = (rm / "src/kernel/gpu/gsp/message_queue_cpu.c").read_text()
    defs = "\n".join([
        extract(priv, r"^typedef struct GSP_MSG_QUEUE_ENCRYPTION_TAG", r"^ct_assert"),
        extract(priv, r"^typedef struct _message_queue_info", r"^typedef struct MESSAGE_QUEUE_COLLECTION"),
        function(priv, "gspMsgQueueBytesToElements"),
    ])
    defs = re.sub(r"\bstatic NV_INLINE\b", "static inline", defs)
    funcs = function(mq, "GspMsgQueueSendCommand") + "\n\n" + function(mq, "GspMsgQueueReceiveStatus")
    text = HARNESS
    for key, value in {"DEFS": defs, "FUNCS": funcs, "STEPS": "\n".join("    " + c_step(s) for s in SCRIPT),
                       "CMD": hex(CMD_SIZE), "STAT": hex(STAT_SIZE), "CQH": hex(CQH), "CQT": hex(CQT),
                       "MQH": hex(MQH), "MQT": hex(MQT)}.items():
        text = text.replace(f"@@{key}@@", value)
    return text


COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def run(root: Path) -> str:
    rm = root / "src/nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        main_c, exe = Path(tmp) / "elem_ref.c", Path(tmp) / "elem_ref"
        main_c.write_text(harness(root))
        stubs = Path(tmp) / "stubs.c"
        stubs.write_text("#include <string.h>\n#include <stddef.h>\n"
                         "void *portMemCopy(void *d, size_t dl, const void *s, size_t sl) "
                         "{ (void)dl; return memcpy(d, s, sl); }\n"
                         "void *portMemSet(void *d, unsigned char v, size_t l) { return memset(d, v, l); }\n")
        inc = ["-I", str(rm / "arch/nvalloc/common/inc")]
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), *inc]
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
    if op == "send":
        return f"Step::Send {{ nvdm_type: {a[0]:#x}, size: {a[1]:#x}, seed: {a[2]}, budget: {a[3]} }}"
    if op == "take":
        return f"Step::Take({a[0]})"
    if op == "recv":
        return "Step::Recv"
    if op == "post":
        magic, total, mctp, nvdm_hdr, size, seed, submit = a
        return (f"Step::Post {{ magic: {magic:#x}, total: {total:#x}, mctp: {mctp:#x}, nvdm: {nvdm_hdr:#x}, "
                f"size: {size:#x}, seed: {seed}, submit: {submit} }}")
    raise ValueError(op)


def render(trace: str) -> str:
    lines = [
        f"// Generated by tools/oracle_gmc_msgq_elem.py from NVIDIA open-gpu-kernel-modules {TREE['version']} "
        "(message_queue_cpu.c, msgq.c); do not edit.",
        f"pub(super) const CMD_SIZE: u32 = {CMD_SIZE:#x};",
        f"pub(super) const STAT_SIZE: u32 = {STAT_SIZE:#x};",
        "#[rustfmt::skip]",
        "pub(super) const SCRIPT: &[ElemStep] = &[",
        *[f"    {rust_step(s)}," for s in SCRIPT],
        "];",
        "/// Results, register accesses, timeout checks (`T`), GSP-side element hashes (`E`) and store hashes in order.",
        "#[rustfmt::skip]",
        "pub(super) const TRACE: &[&str] = &[",
        *[f'    "{line}",' for line in trace.splitlines()],
        "];",
    ]
    return "\n".join(lines).replace("Step::", "ElemStep::") + "\n"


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
        print("msgq element vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
