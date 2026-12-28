#!/usr/bin/env python3
"""Derive the per-engine stage callback work list from the live dispatch labels.

Input is the observed original-driver capture in
reports/gpu-live-engine-labels.json. The output lists every immediate callback
that is not one of the three shared default no-ops. It records what the
original attempted on a GV100; it does not say which callbacks the Rust driver
implements, and PreInit callbacks were not part of that capture.
"""
import argparse
from collections import Counter
import hashlib
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SOURCE = ROOT / "reports/gpu-live-engine-labels.json"
DEFAULT_OUTPUT = ROOT / "reports/gpu-stage-engine-worklist.json"
STAGES = ("InitUnlocked", "InitLocked", "PreLoad", "Load")
DIGEST = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
SLOTS = {
    0x30: "ConstructEngine",
    0x38: "InitMissing",
    0x40: "PreInitLocked",
    0x48: "PreInitUnlocked",
    0x50: "InitLocked",
    0x58: "InitUnlocked",
    0x60: "PreLoad",
    0x68: "Load",
    0x70: "PostLoad",
    0x78: "PreUnload",
    0x80: "Unload",
    0x88: "PostUnload",
    0x90: "StateDestroy",
    0x98: "IsPresent",
}
_MOV_RAX_ANY_LOAD_RE = re.compile(
    r"\bmov\s+rax,\s*qword\s+ptr\s+\[rax[^\]]*\]",
    re.IGNORECASE,
)
_MOV_RAX_DISP_RE = re.compile(
    r"\[rax\s*\+\s*(0x[0-9a-f]+|\d+)\]",
    re.IGNORECASE,
)


def _discover_rm_object(explicit=None) -> Path:
    if explicit is not None:
        return Path(explicit).expanduser().resolve()
    candidates = []
    for var in ("NV_RS_RM_OBJECT", "NV_KERNEL_O_BINARY"):
        val = os.environ.get(var)
        if val:
            candidates.append(Path(val).expanduser())
    env_kernel = os.environ.get("NV_RS_KERNEL_SRC")
    if env_kernel:
        candidates.append(Path(env_kernel).expanduser() / "nvidia/nv-kernel.o_binary")
    env_analysis = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if env_analysis:
        candidates.append(
            Path(env_analysis).expanduser() / "extracted/kernel/nvidia/nv-kernel.o_binary"
        )
    candidates.extend(
        [
            Path.home()
            / "nvidia-driver/analysis-580.178.04/extracted/kernel/nvidia/nv-kernel.o_binary",
            Path("/usr/src/nvidia-580.178.04/nvidia/nv-kernel.o_binary"),
            Path("/usr/src/nvidia-srv-580.178.04/nvidia/nv-kernel.o_binary"),
        ]
    )
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()
    return candidates[0].resolve()


def _parse_elf64(raw: bytes):
    """Parse ELF64 .text, .symtab, .strtab, and .rela.rodata using stdlib only."""
    if len(raw) < 64 or raw[:4] != b"\x7fELF" or raw[4] != 2 or raw[5] != 1:
        raise SystemExit("RM object is not a little-endian ELF64 file")
    e_shoff = struct.unpack_from("<Q", raw, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", raw, 58)
    if e_shoff == 0 or e_shentsize < 64 or e_shoff + e_shentsize > len(raw):
        raise SystemExit("ELF64 section header table missing or truncated")
    sh0 = struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff)
    if e_shnum == 0:
        e_shnum = sh0[5]
    if e_shstrndx == 0xFFFF:
        e_shstrndx = sh0[6]
    if e_shoff + e_shnum * e_shentsize > len(raw) or e_shstrndx >= e_shnum:
        raise SystemExit("ELF64 section headers out of bounds")
    headers = [
        struct.unpack_from("<IIQQQQIIQQ", raw, e_shoff + i * e_shentsize)
        for i in range(e_shnum)
    ]
    _, _, _, _, shstr_off, shstr_size, _, _, _, _ = headers[e_shstrndx]
    shstr = raw[shstr_off : shstr_off + shstr_size]

    idx_by_name = {}
    data_by_name = {}
    for number, hdr in enumerate(headers):
        sh_name, sh_type, _flags, _addr, sh_offset, sh_size, *_rest = hdr
        end = shstr.find(b"\0", sh_name)
        name = shstr[sh_name : end if end != -1 else len(shstr)].decode("utf-8", errors="replace")
        idx_by_name[name] = number
        data_by_name[name] = b"" if sh_type == 8 else raw[sh_offset : sh_offset + sh_size]

    for required in (".text", ".symtab", ".strtab", ".rela.rodata"):
        if required not in data_by_name:
            raise SystemExit(f"ELF64 object missing required section {required}")

    strtab = data_by_name[".strtab"]
    symbols = []
    for name_off, _info, _other, shndx, value, size in struct.iter_unpack(
        "<IBBHQQ", data_by_name[".symtab"]
    ):
        end = strtab.find(b"\0", name_off)
        name = strtab[name_off : end if end != -1 else len(strtab)].decode("utf-8", errors="replace")
        symbols.append((name, shndx, value, size))

    rela_rodata = list(struct.iter_unpack("<QQq", data_by_name[".rela.rodata"]))
    return idx_by_name[".text"], data_by_name[".text"], symbols, rela_rodata


def _wrapper_slot_from_bytes(code: bytes, sym_size: int) -> int | None:
    """Return the vtable displacement a <=48-byte thunk jumps through, or None."""
    if sym_size > 48 or not code:
        return None
    try:
        from capstone import CS_ARCH_X86, CS_MODE_64, Cs

        disassembler = Cs(CS_ARCH_X86, CS_MODE_64)
        loads = [
            f"{ins.mnemonic} {ins.op_str}"
            for ins in disassembler.disasm(code, 0)
            if _MOV_RAX_ANY_LOAD_RE.search(f"{ins.mnemonic} {ins.op_str}")
        ]
        if len(loads) != 1:
            return None
        match = _MOV_RAX_DISP_RE.search(loads[0])
        return int(match[1], 0) if match else None
    except ImportError:
        pass

    with tempfile.NamedTemporaryFile(suffix=".bin") as tmp:
        tmp.write(code)
        tmp.flush()
        out = subprocess.check_output(
            ["objdump", "-b", "binary", "-m", "i386:x86-64", "-D", "-M", "intel", tmp.name],
            text=True,
            timeout=60,
        )
    loads = [
        m.group(0)
        for line in out.splitlines()
        if (m := _MOV_RAX_ANY_LOAD_RE.search(line)) is not None
    ]
    if len(loads) != 1:
        return None
    match = _MOV_RAX_DISP_RE.search(loads[0])
    return int(match[1], 0) if match else None


def build_report(source_path: Path, rm_object_path: Path) -> dict:
    if not source_path.is_file():
        raise SystemExit(f"Missing live engine labels input: {source_path}")
    if not rm_object_path.is_file():
        raise SystemExit(
            f"Missing 580.178.04 nv-kernel.o_binary: {rm_object_path} "
            "(set NV_RS_RM_OBJECT, NV_RS_KERNEL_SRC, NV_RS_ANALYSIS_ROOT, or --rm-object)"
        )

    raw = source_path.read_bytes()
    labels = json.loads(raw)
    engines = []
    unique = {}
    for engine in labels["engines"]:
        callbacks = {}
        for stage in STAGES:
            callback = engine["callbacks"].get(stage)
            if callback and not callback.get("shared_default_noop"):
                callbacks[stage] = callback["symbol"]
                unique.setdefault(callback["symbol"], stage)
        engines.append(
            {
                "engine_ordinal0": engine["engine_ordinal0"],
                "class_label": engine.get("class_label"),
                "load_position0": engine["phase_positions0"].get("Load"),
                "callbacks": callbacks,
            }
        )
    resolved_source = source_path.resolve()
    try:
        source_label = resolved_source.relative_to(ROOT).as_posix()
    except ValueError:
        source_label = str(resolved_source)
    report = {
        "source": source_label,
        "source_sha256": hashlib.sha256(raw).hexdigest(),
        "scope": "Observed immediate engine callbacks on the first GV100 object group under the "
        "original driver. Callbacks are wrappers that may dispatch to a selected HAL "
        "body. No PreInit callbacks, completion status or Rust coverage is recorded.",
        "engine_count": len(engines),
        "engines_with_callbacks": sum(1 for engine in engines if engine["callbacks"]),
        "callback_attempts": sum(len(engine["callbacks"]) for engine in engines),
        "unique_callbacks": len(unique),
        "unique_callbacks_by_stage": {
            stage: sorted(name for name, first in unique.items() if first == stage)
            for stage in STAGES
        },
        "engines": engines,
    }

    rm_bytes = rm_object_path.read_bytes()
    got_digest = hashlib.sha256(rm_bytes).hexdigest()
    if got_digest != DIGEST:
        raise SystemExit(
            f"SHA-256 mismatch for {rm_object_path}: expected {DIGEST}, got {got_digest}"
        )

    metadata = {}
    roots = {}
    for entry in labels["method_catalog"].values():
        for candidate in entry["candidates"]:
            roots[int(candidate["metadata_engstate_rodata_offset"], 16)] = (
                int(candidate["root_rtti_rodata_offset"], 16),
                candidate["engstate_subobject_offset"],
            )
        if entry.get("shared_default_noop"):
            continue
        offsets = {
            int(candidate["metadata_engstate_rodata_offset"], 16)
            for candidate in entry["candidates"]
        }
        metadata.setdefault(entry["symbol"], set()).update(offsets)

    wanted = {}
    for engine in labels["engines"]:
        found = None
        for callback in engine["callbacks"].values():
            offsets = metadata.get(callback["symbol"])
            if offsets:
                found = offsets if found is None else found & offsets
        if found and len(found) == 1:
            wanted[engine["engine_ordinal0"]] = next(iter(found))

    text_index, text, symbols, rela_rodata = _parse_elf64(rm_bytes)
    by_name = {name: (shndx, value, size) for name, shndx, value, size in symbols if name}
    by_value = {
        value: name
        for name, shndx, value, _size in symbols
        if shndx == text_index and name.startswith("_nv")
    }
    needed = {base + slot: (base, slot) for base in set(wanted.values()) for slot in SLOTS}
    resolved = {}
    rodata_relocations = {}
    for r_offset, r_info, r_addend in rela_rodata:
        sym_name, _shndx, sym_value, _sym_size = symbols[r_info >> 32]
        target_name = sym_name or by_value.get(sym_value + r_addend)
        rodata_relocations[r_offset] = target_name
        key = needed.get(r_offset)
        if key is not None:
            resolved[key] = target_name

    stage_to_slot = {stage: slot for slot, stage in SLOTS.items()}
    defaults = {}
    if wanted:
        for slot, stage in SLOTS.items():
            counts = Counter(resolved.get((base, slot)) for base in set(wanted.values()))
            defaults[stage] = counts.most_common(1)[0][0]
    else:
        for stage in SLOTS.values():
            defaults[stage] = None

    static_attempts = Counter()
    for engine in report["engines"]:
        base = wanted.get(engine["engine_ordinal0"])
        if base is None:
            engine["static_slots"] = None
            continue
        slots = {}
        for slot, stage in SLOTS.items():
            name = resolved.get((base, slot))
            if name != defaults[stage]:
                slots[stage] = name
                static_attempts[stage] += 1
        engine["metadata_engstate_rodata_offset"] = hex(base)
        engine["static_slots"] = slots
        for stage in STAGES:
            observed = engine["callbacks"].get(stage)
            static_target = resolved.get((base, stage_to_slot[stage]))
            if observed is None:
                if slots.get(stage) is not None:
                    raise SystemExit(
                        f"Observed/static callback mismatch for engine {engine['engine_ordinal0']} "
                        f"stage {stage}: observed={observed!r}, static={slots.get(stage)!r}"
                    )
            elif observed != static_target:
                raise SystemExit(
                    f"Observed/static callback mismatch for engine {engine['engine_ordinal0']} "
                    f"stage {stage}: observed={observed!r}, static={static_target!r}"
                )

    report["static_scope"] = (
        "static_slots lists every engine-state vtable slot that differs from the most common "
        "target for that slot, read from the original relocations. It is null where the capture "
        "did not identify one class. The four captured stages agree with the static slots for "
        "every engine listed. A static slot is not evidence that the callback ran."
    )
    report["static_default_targets"] = defaults
    report["static_non_default_slots"] = dict(static_attempts)
    report["engines_with_static_slots"] = sum(
        1 for e in report["engines"] if e["static_slots"] is not None
    )

    slot_cache: dict[str, int | None] = {}
    bodies = Counter()
    unique_bodies = set()
    for engine in report["engines"]:
        if not engine.get("static_slots"):
            continue
        root, _ = roots[int(engine["metadata_engstate_rodata_offset"], 16)]
        engine["class_vtable_rodata_offset"] = hex(root)
        resolved_bodies = {}
        for stage, wrapper in engine["static_slots"].items():
            if wrapper not in slot_cache:
                _shndx, st_value, st_size = by_name[wrapper]
                code = bytes(text[st_value : st_value + min(st_size, 64)])
                slot_cache[wrapper] = _wrapper_slot_from_bytes(code, st_size)
            slot = slot_cache[wrapper]
            if slot is None:
                resolved_bodies[stage] = {"wrapper": wrapper, "body": wrapper, "kind": "direct"}
            else:
                body = rodata_relocations.get(root + slot)
                resolved_bodies[stage] = {
                    "wrapper": wrapper,
                    "vtable_slot": hex(slot),
                    "body": body,
                    "kind": "class-vtable",
                }
            bodies[resolved_bodies[stage]["kind"]] += 1
            if resolved_bodies[stage]["body"]:
                unique_bodies.add(resolved_bodies[stage]["body"])
        engine["bodies"] = resolved_bodies

    report["body_scope"] = (
        "bodies maps each non-default slot to the function bound in the class vtable that the "
        "wrapper jumps through, read statically. That function may itself select a HAL variant "
        "by chip at run time; the binding shown is the class's static table, not a traced call."
    )
    report["body_kinds"] = dict(bodies)
    report["unique_bodies"] = len(unique_bodies)
    return report


def _canonical_json(obj: object) -> str:
    return json.dumps(obj, sort_keys=True, separators=(",", ":"))


def _atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp_name = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=path.parent,
            prefix=f".{path.name}.",
            suffix=".tmp",
            delete=False,
        ) as fh:
            tmp_name = fh.name
            fh.write(text)
            fh.flush()
        os.replace(tmp_name, path)
    except BaseException:
        if tmp_name is not None:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
        raise


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Derive or verify the per-engine stage callback work list."
    )
    parser.add_argument("--input", type=Path, default=DEFAULT_SOURCE)
    parser.add_argument("--rm-object", type=Path, default=None)
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    rm_object = _discover_rm_object(args.rm_object)
    report = build_report(args.input, rm_object)
    encoded = json.dumps(report, indent=1) + "\n"

    if args.check:
        if not args.output.is_file():
            raise SystemExit(f"Missing worklist report: {args.output}")
        if _canonical_json(json.loads(args.output.read_text(encoding="utf-8"))) != _canonical_json(report):
            raise SystemExit(f"Stale worklist report: {args.output}")
    else:
        _atomic_write_text(args.output, encoded)

    print(
        f"{report['callback_attempts']} callback attempts, {report['unique_callbacks']} unique, "
        f"across {report['engines_with_callbacks']} of {report['engine_count']} engines"
    )
    print(
        "static non-default slots:",
        report["static_non_default_slots"],
        "for",
        report["engines_with_static_slots"],
        "engines",
    )
    print("bodies:", report["body_kinds"], "unique", report["unique_bodies"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
