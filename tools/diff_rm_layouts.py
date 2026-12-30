#!/usr/bin/env python3
"""Compare the memory layout of the RM structures the GA10x kernel side uses between 580.178.04 and 615.71.09.

For each type below, a probe is compiled against NVIDIA's open kernel modules at both tags (each with its own
`src/nvidia/Makefile` include paths and defines, `-g`), and `gdb -batch -ex 'ptype /o TYPE'` prints every field's
offset and size. The two outputs are compared after normalising whitespace. Command and class numbers are compared
as well. A difference means the 615 path cannot reuse the 580 encoding of that structure.

    OPEN_GPU_ROOT_580=... OPEN_GPU_ROOT_615=... python3 tools/diff_rm_layouts.py [--show]

Exit status 0 = every listed layout and number is identical; 1 = differences (listed).
"""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import DEFINES, PRELUDE_SOURCE, checkout_release, makefile_flags  # noqa: E402

HEADERS = [
    "ctrl/ctrl2080.h", "ctrl/ctrl0080.h", "ctrl/ctrl90f1.h", "ctrl/ctrla06c.h", "ctrl/ctrla06f.h",
    "nvos.h", "class/cl0000.h", "class/cl0080.h", "class/cl2080.h", "class/cla06c.h", "class/cl9067.h",
    "class/cl90f1.h", "alloc/alloc_channel.h", "class/cl0070.h", "class/clb0b5sw.h", "class/cl0005.h",
    "class/cl83de.h", "class/clcb33.h", "class/clc640.h", "class/cl00de.h",
]

# (what uses it, type): the kernel side's RPCs, controls and allocs
KERNEL_TYPES = [
    ("RPC header", "rpc_message_header_v"),
    ("GSP_RM_ALLOC", "rpc_gsp_rm_alloc_v03_00"),
    ("GSP_RM_CONTROL", "rpc_gsp_rm_control_v03_00"),
    ("FREE", "rpc_free_v03_00"),
    ("boot_rm 0x20800a32", "NV2080_CTRL_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO_PARAMS"),
    ("boot_rm 0x20800a2a", "NV2080_CTRL_INTERNAL_STATIC_KGR_GET_INFO_PARAMS"),
    ("boot_rm 0x20800a48", "NV2080_CTRL_INTERNAL_STATIC_KGR_GET_PDB_PROPERTIES_PARAMS"),
    ("boot_rm 0x20801112", "NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_PARAMS"),
    ("events 0x20800a5c", "NV2080_CTRL_INTERNAL_INTR_GET_KERNEL_TABLE_PARAMS"),
    ("objects 0x90f10106", "NV90F1_CTRL_VASPACE_COPY_SERVER_RESERVED_PDES_PARAMS"),
    ("objects 0x20802a08", "NV2080_CTRL_CE_GET_FAULT_METHOD_BUFFER_SIZE_PARAMS"),
    ("objects 0xa06c010a", "NVA06C_CTRL_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS_PARAMS"),
    ("objects 0x2080012b", "NV2080_CTRL_GPU_PROMOTE_CTX_PARAMS"),
    ("objects 0x2080012c", "NV2080_CTRL_GPU_EVICT_CTX_PARAMS"),
    ("objects 0xa06f0112", "NVA06F_CTRL_STOP_CHANNEL_PARAMS"),
    ("objects 0x00801813", "NV0080_CTRL_DMA_SET_PAGE_DIRECTORY_PARAMS"),
    ("objects 0x00801814", "NV0080_CTRL_DMA_UNSET_PAGE_DIRECTORY_PARAMS"),
    ("route 0x20801228", "NV2080_CTRL_GR_GET_INFO_V2_PARAMS"),
    ("alloc root", "NV0000_ALLOC_PARAMETERS"),
    ("alloc device", "NV0080_ALLOC_PARAMETERS"),
    ("alloc subdevice", "NV2080_ALLOC_PARAMETERS"),
    ("alloc channel group 0xa06c", "NV_CHANNEL_GROUP_ALLOCATION_PARAMETERS"),
    ("alloc context share 0x9067", "NV_CTXSHARE_ALLOCATION_PARAMETERS"),
    ("alloc channel", "NV_CHANNEL_ALLOC_PARAMS"),
    ("alloc vaspace 0x90f1", "NV_VASPACE_ALLOCATION_PARAMETERS"),
    ("alloc memory", "NV_MEMORY_ALLOCATION_PARAMS"),
    # the remaining classes a CUDA context allocates (stock 615 capture, cuda_basic.py)
    ("alloc virtual memory 0x50a0", "NV_MEMORY_VIRTUAL_ALLOCATION_PARAMS"),
    ("alloc compute 0xc9c0", "NV_GR_ALLOCATION_PARAMETERS"),
    ("alloc copy 0xc7b5", "NVB0B5_ALLOCATION_PARAMETERS"),
    ("alloc event 0x79", "NV0005_ALLOC_PARAMETERS"),
    ("alloc debugger 0x83de", "NV83DE_ALLOC_PARAMETERS"),
    ("alloc RUSD 0xde", "NV00DE_ALLOC_PARAMETERS"),
    ("alloc CC 0xcb33", "NV_CONFIDENTIAL_COMPUTE_ALLOC_PARAMS"),
    ("alloc MIG monitor 0xc640", "NVC640_ALLOCATION_PARAMETERS"),
]

# the RM API escape parameter blocks userspace (libcuda, NVML) passes through /dev/nvidia*
USERSPACE_TYPES = [(n, n) for n in [
    "NVOS00_PARAMETERS", "NVOS02_PARAMETERS", "NVOS21_PARAMETERS", "NVOS32_PARAMETERS", "NVOS33_PARAMETERS",
    "NVOS34_PARAMETERS", "NVOS38_PARAMETERS", "NVOS39_PARAMETERS", "NVOS46_PARAMETERS", "NVOS47_PARAMETERS",
    "NVOS54_PARAMETERS", "NVOS55_PARAMETERS", "NVOS56_PARAMETERS", "NVOS57_PARAMETERS", "NVOS64_PARAMETERS",
    "nv_ioctl_nvos02_parameters_with_fd", "nv_ioctl_nvos33_parameters_with_fd", "nv_ioctl_card_info_t",
    "nv_ioctl_rm_api_version_t", "nv_ioctl_register_fd_t", "nv_ioctl_alloc_os_event_t", "nv_ioctl_free_os_event_t",
    "nv_ioctl_status_code_t", "nv_ioctl_numa_info_t", "nv_ioctl_set_numa_status_t", "nv_ioctl_export_to_dma_buf_fd_t",
    "nv_ioctl_wait_open_complete_t", "nv_ioctl_sys_params_t", "nv_ioctl_xfer_t",
    "nv_ioctl_query_device_intr_t",
]]
TYPES = KERNEL_TYPES
NUMBERS = [
    "NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO", "NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_INFO",
    "NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_PDB_PROPERTIES", "NV2080_CTRL_CMD_FIFO_GET_DEVICE_INFO_TABLE",
    "NV2080_CTRL_CMD_INTERNAL_INTR_GET_KERNEL_TABLE", "NV90F1_CTRL_CMD_VASPACE_COPY_SERVER_RESERVED_PDES",
    "NV2080_CTRL_CMD_CE_GET_FAULT_METHOD_BUFFER_SIZE", "NVA06C_CTRL_CMD_INTERNAL_PROMOTE_FAULT_METHOD_BUFFERS",
    "NV2080_CTRL_CMD_GPU_PROMOTE_CTX", "NV2080_CTRL_CMD_GPU_EVICT_CTX", "NVA06F_CTRL_CMD_STOP_CHANNEL",
    "NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY", "NV0080_CTRL_CMD_DMA_UNSET_PAGE_DIRECTORY",
    "NV2080_CTRL_CMD_GR_GET_INFO_V2", "NV2080_CTRL_INTERNAL_GR_MAX_ENGINES",
    "NV2080_CTRL_INTERNAL_ENGINE_CONTEXT_PROPERTIES_ENGINE_ID_COUNT",
    # the device info table (0x20801112): entry count, engineData[] size and the two indices ga10x.rs reads, the
    # pbdma and name array sizes
    "NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_MAX_ENTRIES", "NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_ENGINE_DATA_TYPES",
    "NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_ENGINE_MAX_PBDMA",
    "NV2080_CTRL_FIFO_GET_DEVICE_INFO_TABLE_ENGINE_MAX_NAME_LEN",
    "ENGINE_INFO_TYPE_RM_ENGINE_TYPE", "ENGINE_INFO_TYPE_RUNLIST",
    # the GR info index of the subcontext count (0x20800a2a)
    "NV2080_CTRL_GR_INFO_INDEX_MAX_SUBCONTEXT_COUNT",
    "NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC", "NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL", "NV_VGPU_MSG_FUNCTION_FREE",
]
# enum constants (rpc_global_enums.h, gpu/fifo/engine_info.h), not macros: #ifdef cannot see them, so they are printed
# directly (a tree that lacks one fails the probe build instead of reporting it undefined)
ENUM_NUMBERS = {"NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC", "NV_VGPU_MSG_FUNCTION_GSP_RM_CONTROL", "NV_VGPU_MSG_FUNCTION_FREE",
                "ENGINE_INFO_TYPE_RM_ENGINE_TYPE", "ENGINE_INFO_TYPE_RUNLIST"}


def probe(rm: Path) -> str:
    prelude = [line for line in (rm / PRELUDE_SOURCE).read_text().splitlines()[:150]
               if re.match(r"#(include|define|undef)\b", line)]
    lines = ["#include <stdatomic.h>", "#include <stdio.h>", "#include <stddef.h>", *prelude]
    lines += [f'#include "{h}"' for h in HEADERS]
    lines.append('#include "kernel/gpu/fifo/engine_info.h"')
    lines += ['#include "nv-ioctl.h"', '#include "nv-ioctl-numa.h"', '#include "nv-ioctl-numbers.h"', '#include "nv-unix-nvos-params-wrappers.h"']
    if "nv_ioctl_query_device_intr_t" not in (rm.parent.parent / "kernel-open/common/inc/nv-ioctl.h").read_text():
        lines.append("typedef nv_ioctl_query_device_intr nv_ioctl_query_device_intr_t;")
    lines += [f"{t} *probe_{i};" for i, (_, t) in enumerate(TYPES)]
    # no stand-in value for a number a tree lacks: it prints "undefined" and counts as MISSING, never as "same"
    lines.append("int main(void) {")
    for n in NUMBERS:
        if n in ENUM_NUMBERS:
            lines.append(f'    printf("{n} %lld\\n", (long long)({n}));')
        else:
            lines.append(f'#ifdef {n}\n    printf("{n} %lld\\n", (long long)({n}));\n#else\n    printf("{n} undefined\\n");\n#endif')
    lines.append("    return 0; }")
    return "\n".join(lines) + "\n"


TOOL_TIMEOUT = 120
PROBE_TIMEOUT = 30


def build(root: Path, rm: Path, src: Path, exe: Path, tag: str):
    r = subprocess.run(
        ["gcc", "-std=gnu11", "-w", "-g", "-O0", *DEFINES, *makefile_flags(rm),
         "-I", str(rm / "arch/nvalloc/common/inc"), "-I", str(root / "kernel-open/common/inc"),
         "-I", str(rm / "arch/nvalloc/unix/include"), "-include", "stdatomic.h", str(src), "-o", str(exe)],
        cwd=rm,
        capture_output=True,
        text=True,
        check=False,
        timeout=TOOL_TIMEOUT,
    )
    if r.returncode != 0:
        sys.stderr.write(r.stderr[-6000:])
        raise SystemExit(f"probe build failed for {tag}")


# a member declaration as gdb's plain ptype prints it: `type name;`, `type name[n];`, `type name[];`
MEMBER = re.compile(r"^(?:[\w ]+?[\s\*]+)?(\w+)(\[\d*\])?;$")


def compiled_layouts(root: Path, rm: Path, tmp: Path, tag: str, header: str, plain: dict) -> dict:
    """gdb prints no offsets (`ptype /o`) for a struct that ends in a flexible array member: its layout is taken
    from the compiler instead, `/* offset | size */ member` per member as gdb's plain ptype lists them (size `-` for
    the flexible array) and the total size."""
    lines = [header, "int main(void) {"]
    for t, body in plain.items():
        lines.append(f'    printf("@@{t}\\n");')
        for decl in body.splitlines()[1:-1]:
            m = MEMBER.match(decl)
            if not m:
                raise SystemExit(f"{tag}: {t}: member `{decl}` not understood")
            field, flex = m.group(1), m.group(2) == "[]"
            size = '"-"' if flex else f"sizeof((({t} *)0)->{field})"
            fmt = "%s" if flex else "%zu"
            lines.append(f'    printf("/* %zu | {fmt} */ {decl}\\n", offsetof({t}, {field}), {size});')
        lines.append(f'    printf("/* total size (bytes): %zu */\\n", sizeof({t}));')
    lines.append("    return 0; }")
    src, exe = tmp / f"probe-{tag}-flex.c", tmp / f"probe-{tag}-flex"
    src.write_text("\n".join(lines) + "\n")
    build(root, rm, src, exe, tag)
    out = subprocess.run(
        [str(exe)],
        capture_output=True,
        text=True,
        check=True,
        timeout=PROBE_TIMEOUT,
    ).stdout
    layouts = {}
    for chunk in out.split("@@")[1:]:
        name, _, body = chunk.partition("\n")
        layouts[name.strip()] = plain[name.strip()].splitlines()[0] + "\n" + body.strip()
    return layouts


def collect(root: Path, tmp: Path, tag: str):
    root = root.resolve()  # the compiler runs in rm: every path handed to it is absolute
    rm = root / "src/nvidia"
    src, exe = tmp / f"probe-{tag}.c", tmp / f"probe-{tag}"
    text = probe(rm)
    src.write_text(text)
    build(root, rm, src, exe, tag)
    numbers = dict(
        line.split(" ", 1)
        for line in subprocess.run(
            [str(exe)],
            capture_output=True,
            text=True,
            check=True,
            timeout=PROBE_TIMEOUT,
        ).stdout.splitlines()
    )
    cmd = ["gdb", "-batch", "-nx"]
    for _, t in TYPES:
        cmd += ["-ex", f"echo @@{t}\\n", "-ex", f"ptype /o {t}"]
    r = subprocess.run(
        cmd + [str(exe)],
        capture_output=True,
        text=True,
        check=False,
        timeout=TOOL_TIMEOUT,
    )
    if r.returncode != 0:
        sys.stderr.write(r.stderr[-2000:])
        raise SystemExit(f"gdb failed for {tag} (rc {r.returncode})")
    out = r.stdout
    layouts = {}
    for chunk in out.split("@@")[1:]:
        name, _, body = chunk.partition("\n")
        layouts[name.strip()] = "\n".join(" ".join(line.split()) for line in body.splitlines() if line.strip())
    # a struct ending in a flexible array member comes back from gdb without offsets: measured by the compiler
    flexible = {t: b for t, b in layouts.items()
                if "total size (bytes)" not in b and re.search(r"\[\];\n\}$", b)}
    if flexible:
        layouts.update(compiled_layouts(root, rm, tmp, tag, text[:text.index("int main(void) {")], flexible))
    return numbers, layouts


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root580", default=os.environ.get("OPEN_GPU_ROOT_580", ""))
    ap.add_argument("--root615", default=os.environ.get("OPEN_GPU_ROOT_615", ""))
    ap.add_argument("--show", action="store_true", help="print each 615 layout")
    ap.add_argument("--set", choices=["kernel", "userspace"], default="kernel",
                    help="kernel: what the kernel side sends GSP-RM; userspace: the RM API escape blocks")
    args = ap.parse_args()
    if not args.root580 or not args.root615:
        print("need OPEN_GPU_ROOT_580 and OPEN_GPU_ROOT_615")
        return 2
    global TYPES
    TYPES = KERNEL_TYPES if args.set == "kernel" else USERSPACE_TYPES
    root580 = checkout_release(args.root580, "--root580 / OPEN_GPU_ROOT_580", "580.178.04")
    root615 = checkout_release(args.root615, "--root615 / OPEN_GPU_ROOT_615", "615")
    with tempfile.TemporaryDirectory() as d:
        n580, l580 = collect(root580, Path(d), "580")
        n615, l615 = collect(root615, Path(d), "615")
    diffs = 0
    # a value or layout that was not measured on both sides is not "same": it counts as a difference
    for n in NUMBERS:
        a, b = n580.get(n), n615.get(n)
        measured = a not in (None, "undefined") and b not in (None, "undefined")
        same = measured and a == b
        diffs += not same
        label = "same" if same else ("DIFF" if measured else "MISSING")
        print(f"{label}  {n}: {a} / {b}")
    for use, t in TYPES:
        a, b = l580.get(t, "missing"), l615.get(t, "missing")
        pattern = r"total size \(bytes\):[ \t]*(\d+)[ \t]*\*/"
        size = re.search(pattern, b)
        measured = size is not None and re.search(pattern, a) is not None
        same = measured and a == b
        diffs += not same
        label = "same" if same else ("DIFF" if measured else "MISSING")
        print(f"{label}  {use}: {t} ({size.group(1) if size else '?'} bytes)")
        if not same:
            import difflib
            for line in difflib.unified_diff(a.splitlines(), b.splitlines(), "580", "615", lineterm="", n=1):
                print("      " + line)
        elif args.show:
            print("      " + b.replace("\n", "\n      "))
    print(f"{diffs} difference(s)")
    return 1 if diffs else 0


if __name__ == "__main__":
    raise SystemExit(main())
