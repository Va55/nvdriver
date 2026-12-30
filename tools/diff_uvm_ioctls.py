#!/usr/bin/env python3
"""Compare the UVM ioctl interface (`/dev/nvidia-uvm`) of two open-gpu-kernel-modules trees: every ioctl number in
`uvm_ioctl.h` / `uvm_linux_ioctl.h` and the exact layout (gdb `ptype /o`) of every `UVM_*_PARAMS` struct, compiled
from each tree's own headers.

    OPEN_GPU_ROOT_580=... OPEN_GPU_ROOT_615=... python3 tools/diff_uvm_ioctls.py [--show NAME ...]
    OPEN_GPU_ROOT_580=... OPEN_GPU_ROOT_615=... python3 tools/diff_uvm_ioctls.py --check-rust

`--check-rust` checks the routes nvdriver uses under a driver profile's interface (`--profile`, default 615.71.09:
the profile's generated `UVM_ROUTES` first, then the 580 `ROUTES`/`EXT_ROUTES` of `src/nvidia/src/uvm/ioctl.rs`, minus
the profile's `uvm.removed`) against that release's headers: every
615 ioctl nvdriver routes has the 615 size and `rmStatus` offset, `REMOVED_615` is exactly the set 615 dropped,
and no route survives for a command 615 does not have.

Output: one line per ioctl (`same`, `DIFF`, `only580`, `only615`) with its number and 615 size, and a unified diff
of each changed layout.
"""
import argparse
import difflib
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gmc_facts import checkout_release  # noqa: E402

HEADERS = ["uvm_linux_ioctl.h", "uvm_ioctl.h"]
TYPEDEF = re.compile(r"\}\s*(UVM_\w+_PARAMS)\s*;")
TOOL_TIMEOUT = 120
PROBE_TIMEOUT = 30


def _run_bounded(cmd: list[str], *, timeout: int, check: bool = False) -> subprocess.CompletedProcess[str]:
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
    except BaseException:
        for sig, grace in ((signal.SIGTERM, 2), (signal.SIGKILL, 5)):
            try:
                os.killpg(proc.pid, sig)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=grace)
                break
            except subprocess.TimeoutExpired:
                continue
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                pipe.close()
        if proc.poll() is None:
            proc.wait()
        raise
    result = subprocess.CompletedProcess(cmd, proc.returncode, stdout, stderr)
    if check and result.returncode != 0:
        raise subprocess.CalledProcessError(result.returncode, cmd, output=stdout, stderr=stderr)
    return result


def collect(root: Path, tmp: Path, tag: str):
    uvm = root / "kernel-open/nvidia-uvm"
    flags = ["-std=gnu11", "-w", "-D__linux__", "-DNV_64_BITS", "-I", str(uvm), "-I", str(root / "kernel-open/common/inc")]
    head = ["#include <stdio.h>", "#include <stddef.h>", '#include "nvtypes.h"', '#include "nvstatus.h"',
            '#include "nv_uvm_types.h"', '#include "uvm_linux_ioctl.h"']
    hdr = tmp / f"uvm-{tag}-h.c"
    hdr.write_text("\n".join(head) + "\n")
    # what the Linux build sees: macros (-dM) and typedefs after preprocessing (WIN32-only ones drop out)
    macros = _run_bounded(["gcc", *flags, "-E", "-dM", str(hdr)], timeout=TOOL_TIMEOUT, check=True).stdout
    pre = _run_bounded(["gcc", *flags, "-E", "-P", str(hdr)], timeout=TOOL_TIMEOUT, check=True).stdout
    # what the Linux build defines, with each macro's replacement text as the preprocessor sees it
    declared = {m.group(1): m.group(2).strip()
                for m in re.finditer(r"^#define\s+(UVM_\w+)(?:\s+(.*))?$", macros, re.M)
                if m.group(2) is not None}
    text = "\n".join((uvm / h).read_text() for h in HEADERS)
    types = sorted(set(TYPEDEF.findall(pre)))
    # a command is a macro of the two ioctl headers written as UVM_IOCTL_BASE(n), or one with a parameter struct or
    # that uvm.c's ioctl dispatch names (a route macro or a case label: UVM_DEINITIALIZE has no struct), however its
    # value is spelled (a number, another macro); other UVM_ macros are flags or limits. The value is the compiled one.
    dispatch = (uvm / "uvm.c").read_text(errors="replace")
    dispatched = set(re.findall(r"UVM_ROUTE_CMD_\w+\(\s*(UVM_\w+)\s*,", dispatch))
    dispatched |= set(re.findall(r"\bcase\s+(UVM_\w+)\s*:", dispatch))
    in_headers = set(re.findall(r"^\s*#\s*define\s+(UVM_\w+)\b", text, re.M))
    ioctls = {n: declared[n] for n in sorted(in_headers)
              if n in declared and (declared[n].startswith("UVM_IOCTL_BASE") or f"{n}_PARAMS" in types
                                    or n in dispatched)}
    src, exe = tmp / f"uvm-{tag}.c", tmp / f"uvm-{tag}"
    lines = list(head)
    lines += [f"{t} *probe_{i};" for i, t in enumerate(types)]
    lines.append("int main(void) {")
    for name in ioctls:
        lines.append(f'    printf("{name} %llu\\n", (unsigned long long)({name}));')
    lines.append("    return 0; }")
    src.write_text("\n".join(lines) + "\n")
    r = _run_bounded(["gcc", *flags, "-g", "-O0", str(src), "-o", str(exe)], timeout=TOOL_TIMEOUT)
    if r.returncode != 0:
        sys.stderr.write(r.stderr[-4000:])
        raise SystemExit(f"probe build failed for {tag}")
    numbers = dict(
        line.split(" ", 1)
        for line in _run_bounded([str(exe)], timeout=PROBE_TIMEOUT, check=True).stdout.splitlines()
    )
    # one number, one command: two names on one number leave the command unidentified
    by_number = {}
    for name, number in numbers.items():
        if number in by_number:
            raise SystemExit(f"{tag}: {by_number[number]} and {name} are both ioctl {int(number):#x}")
        by_number[number] = name
    cmd = ["gdb", "-batch", "-nx"]
    for t in types:
        cmd += ["-ex", f"echo @@{t}\\n", "-ex", f"ptype /o {t}"]
    r = _run_bounded(cmd + [str(exe)], timeout=TOOL_TIMEOUT)
    layouts = {}
    for chunk in r.stdout.split("@@")[1:]:
        name, _, body = chunk.partition("\n")
        layouts[name.strip()] = "\n".join(" ".join(line.split()) for line in body.splitlines() if line.strip())
    # every struct must have come back with its size: a partial gdb run would make missing layouts look like
    # parameterless commands
    partial = [t for t in types if "total size (bytes)" not in layouts.get(t, "")]
    if r.returncode != 0 or partial:
        sys.stderr.write(r.stderr[-2000:])
        raise SystemExit(f"gdb layouts incomplete for {tag} (rc {r.returncode}): {partial[:5]}")
    return numbers, layouts


ROUTE = re.compile(r'route\(\s*(0x[0-9a-fA-F]+),\s*"(\w+)",\s*(0x[0-9a-fA-F]+|\d+),\s*(0x[0-9a-fA-F]+|\d+),', re.S)


def table(text, name):
    m = re.search(rf"(?:pub const|static) {name}:", text)
    if not m:
        raise SystemExit(f"table {name} not found")
    return text[m.start():text.index("];", m.start())]


def check_rust(n5, n6, l6, profile: str) -> int:
    src = Path(__file__).resolve().parents[1] / "src/nvidia/src"
    rs = (src / "uvm/ioctl.rs").read_text()
    prof_path = src / "profile" / f"v{profile.replace('.', '_')}.rs"
    if not prof_path.is_file():
        raise SystemExit(f"{prof_path}: no driver profile {profile}")
    prof = prof_path.read_text()
    r615, r580, ext = {}, {}, set()
    errors = []
    for text, table_name, routes in ((prof, "UVM_ROUTES", r615), (rs, "ROUTES", r580),
                                     (rs, "EXT_ROUTES", r580)):
        for c, nm, a, b in ROUTE.findall(table(text, table_name)):
            cmd = int(c, 16)
            if cmd in routes:
                errors.append(f"{table_name}: duplicate route {cmd:#x}: {routes[cmd][0]} and {nm}")
                continue
            routes[cmd] = (nm, int(a, 0), int(b, 0))
            if table_name == "EXT_ROUTES":
                ext.add(cmd)
    m = re.search(r"removed:\s*&\[([^\]]*)\]", prof)
    if not m:
        raise SystemExit(f"{prof_path}: uvm.removed not found")
    removed = {int(x, 16) for x in re.findall(r"0x[0-9a-fA-F]+", m.group(1))}
    # removed is about command numbers: a name kept or reused on another number says nothing about the number
    want_removed = {int(v) for v in n5.values()} - {int(v) for v in n6.values()}
    if removed != want_removed:
        errors.append(f"REMOVED_615 {sorted(map(hex, removed))} != 615 drops {sorted(map(hex, want_removed))}")
    by_number = {int(v): k for k, v in n6.items()}
    active = dict(r580)
    active.update(r615)
    checked = 0
    for cmd, (nm, size, st) in sorted(active.items()):
        if cmd in removed and cmd not in r615:
            continue  # a dropped command without a replacement route
        name = by_number.get(cmd)
        if name is None:
            if cmd in ext and cmd not in r615:
                continue  # an nvdriver extension route (not a 615 command): left as it is under 580
            errors.append(f"{nm} {cmd:#x}: not a 615 command")
            continue
        if params_of(name) not in l6:
            continue  # no params struct (collect has every struct the headers declare)
        body = l6[params_of(name)]
        size6 = re.search(r"total size \(bytes\):\s*(\d+)", body)
        st6 = re.search(r"/\* *(\d+) *\| *4 \*/ NV_STATUS rmStatus", body)
        if not size6 or not st6:
            errors.append(f"{nm} {cmd:#x}: {params_of(name)} has no size or rmStatus in its 615 layout")
            continue
        checked += 1
        if (size, st) != (int(size6.group(1)), int(st6.group(1))):
            errors.append(f"{nm} {cmd:#x}: route ({size:#x}, {st:#x}) != 615 ({int(size6.group(1)):#x}, "
                          f"{int(st6.group(1)):#x})")
    for cmd in sorted(set(int(v) for v in n6.values()) - set(active)):
        name = by_number[cmd]
        if params_of(name) in l6:
            errors.append(f"{name} {cmd:#x}: a 615 command without a route")
    for e in errors:
        print("FAIL", e)
    print(f"{checked} routes checked against 615, {len(removed)} removed; {'OK' if not errors else 'FAILED'}")
    return 1 if errors else 0


def params_of(name):
    return f"{name}_PARAMS"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root580", default=os.environ.get("OPEN_GPU_ROOT_580", ""))
    ap.add_argument("--root615", default=os.environ.get("OPEN_GPU_ROOT_615", ""))
    ap.add_argument("--show", nargs="*", default=[], help="print the 615 layout, or the 580 layout for removed ioctls")
    ap.add_argument("--check-rust", action="store_true")
    ap.add_argument("--profile", default="615.71.09", help="driver profile whose UVM routes --check-rust checks")
    args = ap.parse_args()
    if not args.root580 or not args.root615:
        print("need OPEN_GPU_ROOT_580 and OPEN_GPU_ROOT_615")
        return 2
    # the baseline is 580.178.04; the second tree is the checked profile's release (--check-rust) or a 615 tree
    root580 = checkout_release(args.root580, "--root580 / OPEN_GPU_ROOT_580", "580.178.04")
    root615 = checkout_release(args.root615, "--root615 / OPEN_GPU_ROOT_615",
                               args.profile if args.check_rust else "615")
    with tempfile.TemporaryDirectory() as d:
        n5, l5 = collect(root580, Path(d), "580")
        n6, l6 = collect(root615, Path(d), "615")
    if args.check_rust:
        return check_rust(n5, n6, l6, args.profile)
    diffs = 0
    names = sorted(set(n5) | set(n6), key=lambda n: int(n6.get(n, n5.get(n))))
    for name in names:
        t = params_of(name)
        if name not in n6 or name not in n5:
            diffs += 1
            where = "only580" if name not in n6 else "only615"
            print(f"{where:7s} {int(n5.get(name, n6.get(name))):#010x} {name}")
            layout = (l5 if name not in n6 else l6).get(t)
            if name in args.show and layout:
                print("        " + layout.replace("\n", "\n        "))
            continue
        a, b = l5.get(t), l6.get(t)
        size = re.search(r"total size \(bytes\):\s*(\d+)", b or "")
        same = n5[name] == n6[name] and a == b
        diffs += not same
        print(f"{'same' if same else 'DIFF':7s} {int(n6[name]):#010x} {name} "
              f"({size.group(1) if size else 'no params struct'} bytes)")
        if not same:
            if n5[name] != n6[name]:
                print(f"        number {int(n5[name]):#x} -> {int(n6[name]):#x}")
            for line in difflib.unified_diff((a or "").splitlines(), (b or "").splitlines(), "580", "615",
                                             lineterm="", n=1):
                print("        " + line)
        if name in args.show:
            print("        " + (b or "").replace("\n", "\n        "))
    print(f"{diffs} difference(s)")
    return 1 if diffs else 0


if __name__ == "__main__":
    raise SystemExit(main())
