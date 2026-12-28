#!/usr/bin/env python3
"""Record NVIDIA's 615.71.09 GMCAPI request/response/event handling for the `gsp_615.rs` GMCAPI functions.

Three functions are cut out of NVIDIA's open kernel modules at tag 615.71.09 and compiled with the tree's own flags
and the include prelude of `message_queue_cpu.c`:

  * `gmcapiDispatch` (`src/kernel/core/gmcapi_impl.c`) with the real `gmcapi_table.h`; every handler is a stub
    that logs `H <id> <inParamSize>`, and `gpuSendGmcRpc` (the forward to GSP-RM) logs `RPC <id>`;
  * `gpuSendGmcRpc_KERNEL` (`src/kernel/gpu/gpu.c`) over a fake `OBJRPC`; `kgspSendRpc` logs the NVDM type, size
    and the staged bytes, then (for a synchronous call) puts the scripted answer into the message buffer. Two
    shapes exist: 615 takes a `GMCAPI_HEADER` and the caller's buffers and leaves the answer's header in it; from 620
    on it takes the `GMCAPI_CONTEXT`, also refuses a `maxOutParamSize` past the payload, and returns GSP-RM's status
    (`ctx_shape`). A request step then logs `-> <return> <outParamSize> <status> <size> <sequence>` of the message
    buffer's header, which is cleared before the step;
  * `_kgspRpcDrainOneEvent` (`src/kernel/gpu/gsp/kernel_gsp.c`); `GspMsgQueueReceiveStatus` hands out scripted
    records, `_kgspProcessRpcEvent` logs `EV <function> <sequence>`, and `gmcapiCommand` is the real inline one
    over the real `gmcapiDispatch` above.

The script covers every table entry as an event with a short, exact and long request, unknown IDs, requests up
to and over `maxRpcSize`, responses with an error status, an oversized response, and the matching rules (function,
command ID, sequence, the `expectedFunc == 0` exception, unknown NVDM types). The log goes to
`src/nvidia/src/gpu/gsp_615_gmc_vectors.rs`; `gsp_615_gmc_tests.rs` replays the script on the Rust functions.

    OPEN_GPU_ROOT=/path/to/open-gpu-kernel-modules@<release> python3 tools/oracle_gmc_gmcapi.py [--check]
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests/offline"))
from _process_group import run_process_group  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import DEFINES, PRELUDE_SOURCE, makefile_flags, tree_version  # noqa: E402
from oracle_gmc_static_info import function  # noqa: E402

COMPILE_TIMEOUT = 120
PROBE_TIMEOUT = 30


def _run_bounded(
    cmd: list[str], *, timeout: int, cwd: Path | None = None, check: bool = False
) -> subprocess.CompletedProcess[str]:
    return run_process_group(cmd, timeout=timeout, cwd=cwd, check=check, capture_output=True, text=True)

ROOT = Path(__file__).resolve().parents[1]
# the release whose tree is being read (set by main; the generated header names it)
TREE = {"version": ""}


def default_out(version: str) -> Path:
    """`src/nvidia/src/profile/v<release>/vectors/gmcapi.rs`, where `tools/driver_profile.py add` puts it."""
    return ROOT / "src/nvidia/src/profile" / ("v" + re.sub(r"\W", "_", version)) / "vectors" / "gmcapi.rs"
MAX_RPC = 0x10000 - 0x18
NVDM_RPC, NVDM_GMC = 0x25, 0x26
RESP = 0x01000000


def table_ids(root: Path):
    """The GMCAPI table's command IDs in table order, as the compiler evaluates them (`gmc_keys.gmcapi_table`, the
    profile catalog's own source): decimal or hexadecimal, macros or not, every entry is in."""
    import gmc_keys
    return [row[0] for row in gmc_keys.gmcapi_table(root)]


def ctx_shape(root: Path) -> bool:
    """Whether the tree's `gpuSendGmcRpc_KERNEL` takes the `GMCAPI_CONTEXT` (620 and later) instead of a
    `GMCAPI_HEADER` and the caller's buffers (615)."""
    send = function((root / "src/nvidia/src/kernel/gpu/gpu.c").read_text(), "gpuSendGmcRpc_KERNEL")
    head = send[:send.index("{")]
    if "GMCAPI_CONTEXT" in head:
        return True
    if "GMCAPI_HEADER" in head:
        return False
    raise SystemExit("gpuSendGmcRpc_KERNEL: neither the GMCAPI_HEADER nor the GMCAPI_CONTEXT signature; port it")


def script(root: Path):
    s = []
    # events: every table entry with 0, 79, 80, 200 bytes; unknown IDs
    for cid in table_ids(root):
        for size in (0, 4, 79, 80, 200):
            s.append(("event", cid, size))
    for cid in (0, 0x10000, 0x10006, 0x40002, 0xFFFFFF):
        s.append(("event", cid, 8))
    # requests: (command, sequence, size, max_response, answer status, answer size)
    s += [
        ("request", 0x10001, 7, 0x1800, 48 * 1024, 0, 0x2000),
        ("request", 0x10001, 8, MAX_RPC - 40, 48 * 1024, 0, 48 * 1024),
        ("request", 0x10001, 9, MAX_RPC - 39, 48 * 1024, 0, 0),
        ("request", 0x10001, 10, 64, 48 * 1024, 0x1F, 16),         # GSP-RM reports an error
        ("request", 0x10001, 11, 64, 48 * 1024, 0, 48 * 1024 + 8),  # answer larger than requested
        ("request", 0x10004, 0xFFFFFFFF, 8, 0, 0, 0),
    ]
    if ctx_shape(root):
        # 620: a maxOutParamSize past the payload is refused before anything is staged
        s += [("request", 0x10001, 12, 64, MAX_RPC - 40, 0, 0), ("request", 0x10001, 13, 64, MAX_RPC - 39, 0, 0)]
    # drain: (nvdm type, function/command word, sequence, expected func, expected sequence)
    s += [
        ("drain", NVDM_RPC, 76, 5, 76, 5), ("drain", NVDM_RPC, 76, 5, 76, 6), ("drain", NVDM_RPC, 0x1002, 0, 76, 5),
        ("drain", NVDM_GMC, 0x10001 | RESP, 7, 0x10001, 7), ("drain", NVDM_GMC, 0x10001 | RESP, 8, 0x10001, 7),
        ("drain", NVDM_GMC, 0x10001 | RESP, 7, 0x10004, 7), ("drain", NVDM_GMC, 0x10003, 0, 0, 0),
        ("drain", NVDM_GMC, 0x10003, 3, 0x10003, 3),      # a request with the awaited ID and sequence matches too
        ("drain", NVDM_GMC, 0x40001, 0, 0x10001, 7), ("drain", NVDM_GMC, 0x12345, 0, 0x10001, 7),
        ("drain", NVDM_GMC, 0x10001 | RESP | 0x80000000, 7, 0x10001, 7),
        ("drain", NVDM_GMC, 0, 0, 0, 0),                    # command 0 never matches expectedFunc 0
        ("drain", 0x27, 76, 5, 76, 5), ("drain", 0x10, 0, 0, 0, 0),
    ]
    return s


HARNESS = r"""
#include <stdatomic.h>
#include <stdio.h>
#include <stddef.h>
#include <string.h>
@@PRELUDE@@
#include "gmcapi/gmcapi_base.h"
#include "core/gmcapi_impl.h"
#include "rmgspseq.h"
@@GMCHEADERS@@

#undef NV_PRINTF
#define NV_PRINTF(...) do { } while (0)
#undef NV_ASSERT
#define NV_ASSERT(c) do { if (!(c)) printf("ASSERT\n"); } while (0)
#undef NV_ASSERT_OR_RETURN
#define NV_ASSERT_OR_RETURN(c, r) do { if (!(c)) { printf("ASSERT\n"); return (r); } } while (0)
#undef NV_ASSERT_OK_OR_RETURN
#define NV_ASSERT_OK_OR_RETURN(e) do { NV_STATUS s_ = (e); if (s_ != NV_OK) return s_; } while (0)
#undef NV_ASSERT_OR_ELSE
#define NV_ASSERT_OR_ELSE(c, e) do { if (!(c)) { printf("ASSERT\n"); e; } } while (0)
#undef NV_ASSERT_FAILED
#define NV_ASSERT_FAILED(m) printf("ASSERT\n")

typedef struct { NvU32 maxRpcSize; NvU32 largeRpcSize; NvU32 sequence; NvU8 *message_buffer; void *pMessageQueueInfo; } FakeRpc;
static NvU64 buf[0x10000 / 8];
/* objrpc.h accessors (not in the prelude) and nvport's copy */
#undef rpcGetGmcMessageHeader
#define rpcGetGmcMessageHeader(pRpc) ((GMCAPI_HEADER *)((pRpc)->message_buffer))
#undef rpcGetVgpuMessageHeader
#define rpcGetVgpuMessageHeader(pRpc) ((rpc_message_header_v *)((pRpc)->message_buffer))
void *portMemCopy(void *d, NvLength dl, const void *s, NvLength sl) { (void)dl; return memcpy(d, s, sl); }
void *portMemSet(void *d, NvU8 v, NvLength n) { return memset(d, v, n); }
/* kgspInitRm: largeRpcSize = maxRpcSize (read only by the 620 shape) */
static FakeRpc rpc = { .maxRpcSize = @@MAXRPC@@, .largeRpcSize = @@MAXRPC@@, .message_buffer = (NvU8 *)buf };

/* answer for the next synchronous kgspSendRpc */
static NvU32 answerStatus, answerSize;

static NvU64 fnv(const void *p, NvU32 n)
{
    const NvU8 *b = p; NvU64 h = 0xcbf29ce484222325ull; NvU32 i;
    for (i = 0; i < n; i++) { h ^= b[i]; h *= 0x100000001b3ull; }
    return h;
}

/* ---- gmcapiDispatch with logging handlers ---- */
#define GMCAPI(numeric_id, symbolic_id, handler_func, input_type, output_type, flags, ...) \
    NV_STATUS handler_func(GMCAPI_CONTEXT *c) { printf("H %u %llu\n", (unsigned)(numeric_id), (unsigned long long)c->inParamSize); return NV_OK; }
#include "gmcapi/gmcapi_table.h"
#undef GMCAPI
#undef gpuSendGmcRpc
#define gpuSendGmcRpc stubSendGmcRpc
@@STUBSEND@@
@@DISPATCH@@

/* ---- gpuSendGmcRpc_KERNEL over FakeRpc ---- */
#define OBJRPC FakeRpc
#define rmGpuGroupLockIsOwner(a, b, c) NV_TRUE
#define gpuGetRpc(g) (&rpc)
#undef IS_VIRTUAL
#define IS_VIRTUAL(g) NV_FALSE
/* 620: the vGPU branch's forward (never taken: IS_VIRTUAL is false); declared so newer compilers, which refuse an
   implicit declaration, build it */
#undef rpcGMCControl
#define rpcGMCControl(g, r) ((void)(g), (void)(r), NV_ERR_NOT_SUPPORTED)
#undef IS_GSP_CLIENT
#define IS_GSP_CLIENT(g) NV_TRUE
#undef IS_DCE_CLIENT
#define IS_DCE_CLIENT(g) NV_FALSE
#undef GPU_GET_KERNEL_GSP
#define GPU_GET_KERNEL_GSP(g) ((KernelGsp *)1)
#undef kgspSendRpc
#define kgspSendRpc stubKgspSendRpc
static NV_STATUS stubKgspSendRpc(OBJGPU *g, KernelGsp *k, NvU32 type, NvU32 size, NvBool sync)
{
    GMCAPI_HEADER *h = (GMCAPI_HEADER *)rpc.message_buffer;
    (void)g; (void)k;
    printf("SEND %u %u %d %llu\n", type, size, (int)sync, (unsigned long long)fnv(rpc.message_buffer, size));
    if (sync) { h->command |= GMCAPI_HEADER_COMMAND_FLAGS_RESPONSE; h->response.status = answerStatus; h->size = answerSize; }
    return NV_OK;
}
@@SENDGMC@@
#undef OBJRPC

/* ---- _kgspRpcDrainOneEvent ---- */
#define OBJRPC FakeRpc
static NV_STATUS rxStatus; static NvU32 rxType;
#define GspMsgQueueReceiveStatus stubReceiveStatus
static NV_STATUS stubReceiveStatus(void *q, OBJGPU *g, NvU32 *t) { (void)q; (void)g; *t = rxType; return rxStatus; }
static void _kgspProcessRpcEvent(OBJGPU *g, FakeRpc *r, KernelGspRpcEventHandlerContext c)
{ rpc_message_header_v *m = (rpc_message_header_v *)r->message_buffer; (void)g; (void)c; printf("EV %u %u\n", m->function, m->sequence); }
#define _kgspAddRpcHistoryEntry(...) do { } while (0)
#define _kgspCompleteRpcHistoryEntry(...) do { } while (0)
#define gmcapiCommand(g, cmd, in, size, out, outsz) gmcapiCommandImpl(g, cmd, in, size, out, outsz)
static NV_STATUS gmcapiCommandImpl(OBJGPU *g, NvU32 cmd, const void *in, NvLength size, void *out, NvLength *outsz)
{
    GMCAPI_CONTEXT ctx = { .pGpu = g, .command = cmd, .inParamSize = size, .pInParams = in,
                           .maxOutParamSize = outsz ? *outsz : 0, .pOutParams = out, .flags = 0 };
    if (size >= sizeof(GMCAPI_NONE)) return NV_ERR_GMCAPI_REQUEST_SIZE_TOO_LARGE;
    NV_STATUS st = gmcapiDispatch(&ctx);
    if (outsz) *outsz = (st == NV_OK) ? ctx.outParamSize : 0;
    return st;
}
@@DRAIN@@

int main(void)
{
    static NvU8 data[0x10000], out[0x10000];
    NvU32 i;
    for (i = 0; i < sizeof(data); i++) data[i] = (NvU8)(i * 13 + 5);
@@STEPS@@
    return 0;
}
"""


def c_step(step, ctx=False):
    op, *a = step
    if op == "event":
        cid, size = a
        return (f'printf("event {cid:#x} {size}\\n"); '
                f'printf("-> %u\\n", (unsigned)gmcapiCommandImpl(NULL, {cid:#x}u, data, {size}, NULL, NULL));')
    if op == "request" and ctx:
        cid, seq, size, maxr, st, asz = a
        return (f'{{ GMCAPI_CONTEXT c = {{ .command = {cid:#x}u, .inParamSize = {size}u, .pInParams = data, '
                f'.maxOutParamSize = {maxr}u, .pOutParams = out, .flags = 0 }}; GMCAPI_HEADER *h = (GMCAPI_HEADER *)buf; '
                f'NV_STATUS s; printf("request {cid:#x} {seq} {size}\\n"); memset(buf, 0, sizeof(GMCAPI_HEADER)); '
                f"rpc.sequence = {seq}u; answerStatus = {st}; answerSize = {asz}; s = refSendGmcRpc(NULL, &c); "
                'printf("-> %u %llu %u %u %llu\\n", (unsigned)s, (unsigned long long)c.outParamSize, '
                "(unsigned)h->response.status, h->size, (unsigned long long)h->sequence); }")
    if op == "request":
        cid, seq, size, maxr, st, asz = a
        return (f'{{ GMCAPI_HEADER h = {{0}}; NV_STATUS s; printf("request {cid:#x} {seq} {size}\\n"); '
                f"rpc.sequence = {seq}u; answerStatus = {st}; answerSize = {asz}; "
                f"h.command = {cid:#x}u; h.size = {size}u; h.request.max_response_size = {maxr}u; "
                f"s = refSendGmcRpc(NULL, &h, data, out, NV_TRUE); "
                'printf("-> %u %u %u %llu\\n", (unsigned)s, (unsigned)h.response.status, h.size, '
                "(unsigned long long)h.sequence); }")
    if op == "drain":
        t, word, seq, ef, es = a
        return (f'{{ NV_STATUS s; printf("drain {t:#x} {word:#x} {seq} {ef:#x} {es}\\n"); '
                "memset(buf, 0, 64); rxStatus = NV_OK; "
                f"rxType = {t:#x}; "
                + (f"((GMCAPI_HEADER *)buf)->command = {word:#x}u; ((GMCAPI_HEADER *)buf)->sequence = {seq}u; "
                   "((GMCAPI_HEADER *)buf)->size = 24; "
                   if t != NVDM_RPC else
                   f"((rpc_message_header_v *)buf)->function = {word}u; ((rpc_message_header_v *)buf)->sequence = {seq}u; ")
                + f"s = _kgspRpcDrainOneEvent(NULL, &rpc, {ef:#x}u, {es}u, (KernelGspRpcEventHandlerContext)0, NULL, NULL); "
                'printf("-> %u\\n", (unsigned)s); }')
    raise ValueError(op)


def harness(root: Path) -> str:
    rm = root / "src/nvidia"
    prelude = [line for line in (rm / PRELUDE_SOURCE).read_text().splitlines()[:150]
               if re.match(r"#(include|define|undef)\b", line)]
    dispatch = function((rm / "src/kernel/core/gmcapi_impl.c").read_text(), "gmcapiDispatch")
    sendgmc = function((rm / "src/kernel/gpu/gpu.c").read_text(), "gpuSendGmcRpc_KERNEL")
    sendgmc = sendgmc.replace("gpuSendGmcRpc_KERNEL", "refSendGmcRpc").replace("NV_STATUS\n", "static NV_STATUS\n", 1)
    drain = function((rm / "src/kernel/gpu/gsp/kernel_gsp.c").read_text(), "_kgspRpcDrainOneEvent")
    ctx = ctx_shape(root)
    # every GMCAPI interface header of the release (each declares the parameter types of its commands; 620 adds
    # gmcapi_gr.h and gmcapi_memory.h), not a fixed list: as tools/gmc_keys.py does
    headers = "\n".join(f'#include "gmcapi/{h.name}"' for h in sorted((rm / "interface/gmcapi").glob("gmcapi_*.h"))
                         if h.name != "gmcapi_table.h")
    stub = ("static NV_STATUS stubSendGmcRpc(OBJGPU *g, GMCAPI_CONTEXT *c)\n"
            "{ (void)g; printf(\"RPC %u %u %d\\n\", c->command, (unsigned)c->inParamSize, "
            "(int)!(c->flags & GMCAPI_FLAGS_FIRE_AND_FORGET)); return NV_OK; }" if ctx else
            "static NV_STATUS stubSendGmcRpc(OBJGPU *g, GMCAPI_HEADER *h, const void *in, void *out, NvBool sync)\n"
            "{ (void)g; (void)in; (void)out; printf(\"RPC %u %u %d\\n\", h->command, h->size, (int)sync); return NV_OK; }")
    text = HARNESS
    for k, v in {"PRELUDE": "\n".join(prelude), "GMCHEADERS": headers, "STUBSEND": stub, "DISPATCH": dispatch, "SENDGMC": sendgmc,
                 "DRAIN": drain, "MAXRPC": str(MAX_RPC),
                 "STEPS": "\n".join("    " + c_step(s, ctx) for s in script(root))}.items():
        text = text.replace(f"@@{k}@@", v)
    return text


def run(root: Path) -> str:
    rm = root / "src/nvidia"
    with tempfile.TemporaryDirectory() as tmp:
        src, exe = Path(tmp) / "gmc_ref.c", Path(tmp) / "gmc_ref"
        src.write_text(harness(root))
        flags = ["-std=gnu11", "-w", *DEFINES, *makefile_flags(rm), "-I", str(rm / "arch/nvalloc/common/inc")]
        r = _run_bounded(
            ["gcc", *flags, "-include", "stdatomic.h", str(src), "-o", str(exe)],
            cwd=rm,
            timeout=COMPILE_TIMEOUT,
        )
        if r.returncode != 0:
            sys.stderr.write(r.stderr[-8000:])
            raise SystemExit("compile failed")
        return _run_bounded([str(exe)], timeout=PROBE_TIMEOUT, check=True).stdout


def rust_step(step):
    op, *a = step
    if op == "event":
        return f"GmcStep::Event {{ command: {a[0]:#x}, size: {a[1]} }}"
    if op == "request":
        return ("GmcStep::Request { command: %#x, sequence: %#x, size: %#x, max_response: %#x, status: %#x, "
                "answer_size: %#x }" % tuple(a))
    if op == "drain":
        return ("GmcStep::Drain { nvdm_type: %#x, word: %#x, sequence: %d, expected_func: %#x, "
                "expected_sequence: %d }" % tuple(a))
    raise ValueError(op)


def render(root: Path, trace: str) -> str:
    lines = [
        f"// Generated by tools/oracle_gmc_gmcapi.py from NVIDIA open-gpu-kernel-modules {TREE['version']} "
        "(gmcapi_impl.c, gpu.c, kernel_gsp.c); do not edit.",
        "#[rustfmt::skip]",
        "pub(super) const SCRIPT: &[GmcStep] = &[",
        *[f"    {rust_step(s)}," for s in script(root)],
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
    text = render(root, trace)
    if args.check:
        same = out.is_file() and out.read_text() == text
        print("gmcapi vectors: " + ("up to date" if same else "DIFFER"))
        return 0 if same else 1
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(text)
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
