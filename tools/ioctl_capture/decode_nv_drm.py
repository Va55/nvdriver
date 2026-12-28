#!/usr/bin/env python3
"""Name and decode the DRM ioctls in nv_ioctl_capture.c jsonl captures.

    decode_nv_drm.py CAPTURE.jsonl... [--filter REGEX] [--json] [--summary] [--all]

Core DRM names come from the kernel UAPI headers (<drm/drm.h>), the NVIDIA driver-private ones
(DRM_COMMAND_BASE + index) from the UAPI block of nvidia_rs_drm.c through
tools/check_drm_ioctl_abi.py, and the 620 ioctls we do not implement from the 620 header when
installed. Field offsets and sizes are compiled, never typed: a gcc probe prints them and the
result is cached in target/ioctl_capture/, keyed by the hashes of the headers it read.

Each file is printed in seq (per process) order, and several files are not interleaved. Newer
captures also carry t_ns, the call's CLOCK_MONOTONIC start, which this decoder does not use. Non-DRM records (RM, UVM, NVKMS) are listed under a
generic name with --all. Pointers inside a struct (arrays of handles, points) are shown as
addresses: the capture does not follow them.
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import re
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import check_drm_ioctl_abi as abi  # noqa: E402

DRM_INCLUDE = Path("/usr/include/drm")
NV620_HEADER = abi.STOCK_620_DRM_IOCTL_H
CACHE = abi.ROOT / "target" / "ioctl_capture" / "nv_drm_layout.json"
DRM_COMMAND_BASE, DRM_COMMAND_END = 0x40, 0xA0

# Core structs whose fields are decoded; every other core ioctl is named only.
CORE_DECODED = (
    "drm_gem_close",
    "drm_prime_handle",
    "drm_mode_fb_cmd2",
    "drm_mode_atomic",
    "drm_syncobj_create",
    "drm_syncobj_destroy",
    "drm_syncobj_handle",
    "drm_syncobj_wait",
    "drm_syncobj_timeline_wait",
    "drm_syncobj_array",
    "drm_syncobj_timeline_array",
    "drm_syncobj_transfer",
    "drm_syncobj_eventfd",
)

HEX_FIELD = re.compile(r"(?<!count_)handle|flags|ptr$|addr|user_data|^points$|^id$|modifier")
SIGNED_FIELD = re.compile(r"(^|_)fd$|timeout_nsec|deadline_nsec")


def _core_ioctls() -> dict[int, tuple[str, str | None]]:
    text = (DRM_INCLUDE / "drm.h").read_text()
    table = {}
    for name, nr, struct in re.findall(
        r"#define\s+DRM_IOCTL_(\w+)\s+DRM_IO[RW]*\s*\(\s*(0x[0-9a-fA-F]+)\s*(?:,\s*struct\s+(\w+))?", text
    ):
        table.setdefault(int(nr, 16), (name, struct or None))
    return table


def _nv620_names() -> dict[int, str]:
    if not NV620_HEADER.exists():
        return {}
    return {
        int(nr, 16): name
        for name, nr in re.findall(r"#define\s+DRM_NVIDIA_(\w+)\s+(0x[0-9a-fA-F]+)", NV620_HEADER.read_text())
    }


def _probe_core(structs: list[tuple[str, list[str]]]) -> dict:
    lines = ["int main(void) {", '    printf("{\\n");']
    for i, (name, fields) in enumerate(structs):
        lines.append(f'    printf("    \\"{name}\\": {{\\n");')
        lines += abi.struct_layout_printf(name, fields)
        lines.append(f'    printf("    }}{"," if i + 1 < len(structs) else ""}\\n");')
    lines += ['    printf("}\\n");', "    return 0;", "}"]
    head = "#include <stdio.h>\n#include <stddef.h>\n#include <drm/drm.h>\n\n"
    probe = abi.compile_and_run_c(head + "\n".join(lines) + "\n", [], "core_drm_layout")
    # Second pass: element size of the array fields (the only >8-byte fields in CORE_DECODED).
    arrays = [(s, f) for s, e in probe.items() for f, lay in e["fields"].items() if lay["size"] > 8]
    elems = ", ".join(f"sizeof(((struct {s} *)0)->{f}[0])" for s, f in arrays)
    fmt = ",".join(["%zu"] * len(arrays))
    src = f'{head}int main(void) {{\n    printf("[{fmt}]\\n"{", " if arrays else ""}{elems});\n    return 0;\n}}\n'
    for (s, f), elem in zip(arrays, abi.compile_and_run_c(src, [], "core_drm_elems"), strict=True):
        probe[s]["fields"][f]["elem"] = elem
    return probe


def _cached_layout(key: str) -> dict | None:
    """A cache hit only when the file is a layout object decode() can index."""
    try:
        cached = json.loads(CACHE.read_text())
    except (OSError, ValueError):
        return None
    if not isinstance(cached, dict) or cached.get("key") != key:
        return None
    if not isinstance(cached.get("core"), dict) or not isinstance(cached.get("nv"), dict):
        return None
    return cached


def _umask_file_mode() -> int:
    mask = os.umask(0)
    try:
        return 0o666 & ~mask
    finally:
        os.umask(mask)


def _publish_cache(text: str) -> None:
    CACHE.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=CACHE.parent, prefix=CACHE.name)
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
            os.fchmod(f.fileno(), _umask_file_mode())
        os.replace(tmp, CACHE)  # never leave a truncated cache behind
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def load_layout() -> dict:
    """{"core": {nr: {name, struct, size, fields}}, "nv": {index: {...}}}, from cache or gcc."""
    sources = [abi.RS_DRM_C, DRM_INCLUDE / "drm.h", DRM_INCLUDE / "drm_mode.h", Path(__file__), Path(abi.__file__)]
    nv620 = abi.sha256_file(NV620_HEADER) if NV620_HEADER.exists() else "no-620-header"
    key = hashlib.sha256(("".join(abi.sha256_file(p) for p in sources) + nv620).encode()).hexdigest()
    cached = _cached_layout(key)
    if cached is not None:
        return cached
    uapi_text = (DRM_INCLUDE / "drm.h").read_text() + (DRM_INCLUDE / "drm_mode.h").read_text()
    core_fields = [(s, abi.extract_c_struct_fields(uapi_text, s)) for s in CORE_DECODED]
    core_probe = _probe_core(core_fields)
    core = {}
    for nr, (name, struct) in _core_ioctls().items():
        lay = core_probe.get(struct, {})
        core[nr] = {"name": name, "struct": struct, "size": lay.get("struct_size"), "fields": lay.get("fields", {})}
    specs = abi.DRM_IOCTL_SPECS + abi.DRM_IOCTL_SPECS_620
    nv_probe = abi.compile_and_run_c(abi.rs_drm_probe_source(specs), [], "nv_drm_layout")["ioctls"]
    nv = {nr: {"name": f"NVIDIA_{name}", "struct": None, "size": None, "fields": {}} for nr, name in _nv620_names().items()}
    for suffix, _idx, _st, _f in specs:
        e = nv_probe[suffix]
        nv[e["cmd_index"]] = {"name": f"NVIDIA_{suffix}", "struct": e["struct_name"], "size": e["struct_size"], "fields": e["fields"]}
    layout = {"key": key, "core": core, "nv": nv}
    text = json.dumps(layout, indent=1)
    try:
        _publish_cache(text)
    except OSError as e:
        print(f"warning: could not write DRM layout cache {CACHE}: {e}", file=sys.stderr)
    return json.loads(text)  # int keys become str, as on a cache hit


def _int(raw: bytes, name: str) -> str:
    v = int.from_bytes(raw, "little", signed=bool(SIGNED_FIELD.search(name)))
    return f"{v:#x}" if HEX_FIELD.search(name) else str(v)


def _field_value(buf: bytes, name: str, lay: dict):
    off, size, elem = lay["offset"], lay["size"], lay.get("elem")
    raw = buf[off : off + size]
    if len(raw) < size:
        return None
    if elem:  # arrays such as addfb2 handles[4] / modifier[4]
        return "[" + ",".join(_int(raw[i : i + elem], name) for i in range(0, size, elem)) + "]"
    return _int(raw, name) if size in (1, 2, 4, 8) else raw.hex()


def decode(rec: dict, layout: dict) -> dict:
    req = int(rec["request"], 16)
    typ, nr, size = (req >> 8) & 0xFF, req & 0xFF, (req >> 16) & 0x3FFF
    out = {"seq": rec["seq"], "tid": rec["tid"], "dur_ns": rec.get("dur_ns"), "dev": Path(rec.get("dev", "?")).name, "rc": rec["rc"], "errno": rec["errno"]}
    if typ != ord("d"):
        out.update(name=f"{chr(typ) if 32 < typ < 127 else hex(typ)}_{nr:#04x}", fields={})
        return out
    if DRM_COMMAND_BASE <= nr < DRM_COMMAND_END:
        ent = layout["nv"].get(str(nr - DRM_COMMAND_BASE), {"name": f"NVIDIA_{nr - DRM_COMMAND_BASE:#04x}", "fields": {}})
    else:
        ent = layout["core"].get(str(nr), {"name": f"DRM_{nr:#04x}", "fields": {}})
    out["name"] = ent["name"]
    fin, fout = bytes.fromhex(rec.get("in", "")), bytes.fromhex(rec.get("out", ""))
    fields = {}
    if ent["fields"] and ent.get("size") != size:
        fields["layout_mismatch"] = f"request size {size} != probed {ent.get('size')}"
        fields["in"], fields["out"] = fin.hex(), fout.hex()
    else:
        for fname, lay in ent["fields"].items():
            a = _field_value(fin, fname, lay)
            b = _field_value(fout, fname, lay)
            if fname.lstrip("_").startswith(("pad", "reserved")) and a in (None, "0") and b in (None, "0"):
                continue
            fields[fname] = a if b in (None, a) else f"{a}->{b}"
    out["fields"] = fields
    return out


def read_capture(path: Path) -> list[dict]:
    with path.open(encoding="utf-8") as f:
        return sorted((json.loads(line) for line in f if line.strip()), key=lambda r: r["seq"])


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("captures", nargs="+", type=Path)
    ap.add_argument("--filter", help="regex matched against the ioctl name")
    ap.add_argument("--json", action="store_true", help="one JSON object per ioctl")
    ap.add_argument("--summary", action="store_true", help="counts and errors per ioctl name")
    ap.add_argument("--all", action="store_true", help="also list non-DRM (RM/UVM/NVKMS) records")
    args = ap.parse_args(argv)
    layout = load_layout()
    flt = re.compile(args.filter) if args.filter else None
    counts, errors = collections.Counter(), collections.Counter()
    for path in args.captures:
        for rec in read_capture(path):
            if not args.all and (int(rec["request"], 16) >> 8) & 0xFF != ord("d"):
                continue
            d = decode(rec, layout)
            if flt and not flt.search(d["name"]):
                continue
            if args.summary:
                counts[d["name"]] += 1
                if d["rc"] < 0:
                    errors[(d["name"], d["errno"])] += 1
                continue
            if len(args.captures) > 1:
                d["file"] = path.name
            if args.json:
                print(json.dumps(d))
                continue
            kv = " ".join(f"{k}={v}" for k, v in d["fields"].items())
            res = "ok" if d["rc"] >= 0 else f"rc={d['rc']} errno={d['errno']}"
            src = f"{path.name} " if len(args.captures) > 1 else ""
            print(f"{src}{d['seq']:>7} {d['tid']:>7} {d['dur_ns'] or 0:>11}ns {d['dev']:<11} {d['name']:<36} {res:<6} {kv}".rstrip())
    if args.summary:
        if args.json:
            print(json.dumps({"counts": dict(counts), "errors": [{"name": n, "errno": e, "count": c} for (n, e), c in errors.items()]}))
        else:
            for name, c in counts.most_common():
                errs = ", ".join(f"errno {e}: {n}" for (nm, e), n in errors.items() if nm == name)
                print(f"{c:>8}  {name}" + (f"   errors: {errs}" if errs else ""))
    return 0


if __name__ == "__main__":
    sys.exit(main())
