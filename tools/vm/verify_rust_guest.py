#!/usr/bin/env python3
"""Reject unsupported Rust module code generation before starting a guest."""
from pathlib import Path
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess

R = Path(__file__).resolve().parents[2]


def run(*args):
    return subprocess.check_output(args, text=True, env=dict(os.environ, LC_ALL="C"), timeout=120)


def resolve_rustc():
    requested = os.environ.get("RUSTC") or shutil.which("rustc") or str(Path.home() / ".cargo/bin/rustc")
    compiler = shutil.which(requested)
    if compiler is None:
        raise SystemExit(f"cannot find an executable rustc at {requested}")
    # Keep the executable name: rustup selects its proxy tool via argv[0].
    return Path(compiler).absolute()


def has_defined_symbol(nm_output, symbol):
    return any(
        len(parts) >= 3 and parts[-1] == symbol
        for line in nm_output.splitlines()
        if (parts := line.split())
    )


def read_kernel_options(config):
    """Read generated Kconfig assignments; malformed or empty inputs fail closed."""
    assignment = re.compile(r'CONFIG_([A-Za-z0-9_]+)=(?:[ymn]|-?[0-9]+|0[xX][0-9a-fA-F]+|"(?:[^"\\]|\\.)*")')
    disabled = re.compile(r"# CONFIG_([A-Za-z0-9_]+) is not set")
    options = set()
    seen = set()
    try:
        if config is None or not config.is_file():
            return None
        for raw in config.read_text(encoding="utf-8").splitlines():
            line = raw.strip()
            if not line:
                continue
            if match := assignment.fullmatch(line):
                options.add(line)
            elif match := disabled.fullmatch(line):
                pass
            elif line.startswith("#"):
                continue
            else:
                return None
            if match[1] in seen:
                return None
            seen.add(match[1])
    except (OSError, UnicodeError):
        return None
    # A generated kernel configuration contains enabled/value assignments,
    # not just headers or comments saying that options are disabled.
    return options or None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-flags", help="resolved common Rust flags used to build the guest")
    args = parser.parse_args(argv)
    # A failed probe must not leave the previous run's pass available for packaging.
    report = R / "reports/vm-rust-object-validation.json"
    report.unlink(missing_ok=True)

    O = R / "target/vm-module"
    obj = O / "rust_backing.o_binary"
    module = O / "nv_rs_edu_test.ko"
    for required in (obj, module):
        if not required.is_file():
            raise SystemExit(f"missing guest build artifact: {required}")
    assembly = run("objdump", "-dr", str(obj))
    relocations = run("readelf", "-Wr", str(module))
    sections = run("readelf", "-SW", str(obj))
    fn = ""
    frames = {}
    pushes = {}
    for line in assembly.splitlines():
        m = re.search(r"<([^>]+)>:", line)
        if m:
            fn = m.group(1)
        m = re.search(r"sub\s+\$0x([0-9a-f]+),%rsp", line)
        if m:
            frames[fn] = frames.get(fn, 0) + int(m.group(1), 16)
        if re.search(r"\bpush\s", line):
            pushes[fn] = pushes.get(fn, 0) + 8
    # Conservative static accounting: reserve all fixed subtractions and pushes in
    # a function. This is not a whole-call-chain stack proof; fixed prologues and
    # no dynamic stack adjustment are separately checked for this guest image.
    all_fns = set(frames) | set(pushes)
    usage = {f: frames.get(f, 0) + pushes.get(f, 0) for f in all_fns}
    maximum = max(usage.values(), default=0)
    dynamic = bool(re.search(r"\bsub\s+%[^,]+,%rsp", assembly))
    nm_output = run("nm", "--defined-only", str(obj))
    checks = {
        "no_unsupported_GOT_relocations": "GOT" not in relocations,
        "no_SIMD_x87_registers": not re.search(r"%(?:[xyz]mm\d+|mm\d+|st(?:\(|\b))", assembly),
        "no_Rust_unwind_sections": not re.search(r"\.eh_frame|\.gcc_except_table", sections),
        "bounded_fixed_function_stack": maximum <= 1024,
        "no_dynamic_RSP_subtraction": not dynamic,
        "entrypoint_present": has_defined_symbol(nm_output, "vm_rust_backing"),
    }
    compiler = resolve_rustc()
    # objdump includes instruction prefixes, for example "repz ret" and "notrack jmp".
    mnemonic = r"\t(?:[a-z][a-z0-9]*[ \t]+)*"
    # The selected kernel may differ from the one running the build.
    output = os.environ.get("KERNEL_OUTPUT")
    # A standalone verification without the target configuration cannot
    # establish which mitigations the guest kernel requires. Do not guess
    # from the running host, or omit the check and report a pass.
    config = Path(output) / ".config" if output else None
    options = read_kernel_options(config)
    checks["target_kernel_config"] = options is not None
    if options is not None:
        if "CONFIG_X86_KERNEL_IBT=y" in options:
            flags = args.build_flags or ""
            checks["target_kernel_ibt_flags"] = (
                "-Z cf-protection=branch" in flags and "-C jump-tables=no" in flags
            )
        if options & {"CONFIG_SLS=y", "CONFIG_MITIGATION_SLS=y"}:
            # Later target-feature entries can disable an earlier hardening flag.
            features = {}
            for group in re.findall(r"(?:^|\s)-C\s*target-feature=([^\s]+)", args.build_flags or ""):
                for flag in group.split(","):
                    if flag.startswith(("+", "-")):
                        features[flag[1:]] = flag[0] == "+"
            checks["target_kernel_sls_flags"] = all(
                features.get(name) for name in ("harden-sls-ret", "harden-sls-ijmp")
            )
        if options & {"CONFIG_RETHUNK=y", "CONFIG_MITIGATION_RETHUNK=y"}:
            checks["no_naked_ret_under_rethunk"] = not re.search(mnemonic + r"retq?\b", assembly)
        if options & {"CONFIG_RETPOLINE=y", "CONFIG_MITIGATION_RETPOLINE=y"}:
            checks["no_bare_indirect_branch_under_retpoline"] = not re.search(
                mnemonic + r"(?:callq?|jmpq?)\s+\*", assembly
            )
    d = {
        "passed": all(checks.values()),
        "checks": checks,
        "largest_conservative_function_stack_bytes": maximum,
        "fixed_frame_bytes": frames,
        "conservative_frame_bytes": usage,
        "compiler": {
            "path": str(compiler),
            "sha256": hashlib.sha256(compiler.read_bytes()).hexdigest(),
            "version": run(str(compiler), "-vV"),
        },
        "flags": args.build_flags,
        "module_sha256": hashlib.sha256(module.read_bytes()).hexdigest(),
        "rust_object_sha256": hashlib.sha256(obj.read_bytes()).hexdigest(),
        "scope": "Guest-only image structure/codegen checks. Runtime success is recorded separately. Per-function bound is not a full call-chain proof.",
    }
    report.parent.mkdir(exist_ok=True)
    report.write_text(json.dumps(d, indent=2) + "\n")
    print("Guest Rust object validation:", checks, "maxframe=", maximum)
    return 0 if d["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
