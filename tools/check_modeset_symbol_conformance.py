#!/usr/bin/env python3
"""Verify 100% symbol & CONFIG_MODVERSIONS CRC conformance for stock nvidia-modeset.ko and nvidia-drm.ko.

Checks:
1. Every undefined symbol in stock nvidia-modeset.ko and nvidia-drm.ko that is provided
   by stock nvidia.ko (`nvidia_get_rm_ops`) is exported by
   `kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko`.
2. Every CONFIG_MODVERSIONS CRC in stock nvidia-modeset.ko / nvidia-drm.ko matches
   `nvidia_rs_modeset_bridge.ko`'s Module.symvers 100% (so stock modules load cleanly
   without --force).
3. Every undefined symbol in stock nvidia-drm.ko provided by stock nvidia-modeset.ko
   (`nvKmsKapi*`) has matching CRCs between stock nvidia-drm.ko and stock nvidia-modeset.ko.
4. Every `nv_rs_modeset_*` symbol imported by `nvidia_rs_modeset_bridge.ko` is defined in
   `kernel-open/nvidia/nv-rust.o_binary` and exported by `kernel-open/nvidia_rs.ko` with
   matching CRC.
5. `nvidia_rs.ko` itself does NOT export `nvidia_get_rm_ops` directly (preserving
   side-by-side Dual-GPU Parity compatibility with stock `nvidia.ko` on the host).

`--release` (`make modeset-bridge NV_RS_MODESET_RELEASE=<release>`) names the release the
bridge is built for (580.178.04, another 580.x, or a driver profile's such as 615.71.09); the
exact stock gate runs when the stock nvidia.ko is that release (default: `REFERENCE_DRIVER_VERSION`
of version.mk). With a target stock ABI, even a major-only one, the stock nvidia.ko must be exactly
that release: stock nvidia-modeset.ko accepts only its own release at load. Without CONFIG_MODVERSIONS the CRC checks pass vacuously: run the check without
`--stock-symvers` there. The stock nvidia-drm.ko <- nvidia-modeset.ko pair comparison reads the DRM
module's import CRC records, which only a CONFIG_MODVERSIONS build has; `--stock-symvers` makes that
comparison required, so without the records the check fails.

By default the stock modules are the ones installed on the host
(`modinfo -n nvidia-modeset` / `nvidia-drm` / `nvidia`).  `--stock-modeset-ko`,
`--stock-drm-ko` and `--stock-nvidia-ko` (or the `NV_RS_STOCK_MODESET_KO`,
`NV_RS_STOCK_DRM_KO` / `NV_RS_STOCK_NVIDIA_KO` environment variables) point the
comparison at a stock build tree instead, so the same check can run against a
locally built stock module set.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bridge_modversions as bm  # noqa: E402
from bridge_modversions import (  # noqa: E402
    MODVERSION_SECTION_NAMES,
    VERSION_MK,
    find_tool,
    parse_symvers,
    parse_versions_section,
    read_extended_modversions,
    read_reference_driver_version,
    read_section_bytes,
    run,
    uncompressed_ko,
)
import stock_abi  # noqa: E402

ROOT = Path(__file__).resolve().parents[1]
RUST_OBJ = ROOT / "kernel-open/nvidia/nv-rust.o_binary"
NVIDIA_RS_KO = ROOT / "kernel-open/nvidia_rs.ko"
NVIDIA_RS_SYMVERS = ROOT / "kernel-open/Module.symvers"
BRIDGE_KO = ROOT / "kernel-open/modeset_bridge/nvidia_rs_modeset_bridge.ko"
BRIDGE_SYMVERS = ROOT / "kernel-open/modeset_bridge/Module.symvers"
UVM_BRIDGE_KO = ROOT / "kernel-open/uvm_bridge/nvidia_rs_uvm_bridge.ko"
UVM_BRIDGE_SYMVERS = ROOT / "kernel-open/uvm_bridge/Module.symvers"
REPORT_OUT = ROOT / "reports/modeset-symbol-conformance.json"
PROFILE_DIR = ROOT / "src/nvidia/src/profile"
# nv_rs_modeset_* the bridge imports in either interface form: get_rm_ops_form, alloc_stack, free_stack,
# enumerate_gpus, open_gpu_reset_aware, close_gpu_reset_aware, op, set_callbacks, interface.
BRIDGE_RUST_FFI_COUNT = 9


def parse_elf_symbols(path: Path) -> tuple[set[str], set[str]]:
    return bm.parse_elf_symbols(path, run_fn=run, uncompressed_ko_fn=uncompressed_ko)


def has_modversions_section(ko_path: Path) -> bool:
    return bm.has_modversions_section(ko_path, run_fn=run)


def parse_modversions(path: Path) -> dict[str, str] | None:
    return bm.parse_modversions(
        path,
        find_tool_fn=find_tool,
        uncompressed_ko_fn=uncompressed_ko,
        read_extended_fn=read_extended_modversions,
        has_modversions_fn=has_modversions_section,
        read_section_fn=read_section_bytes,
        parse_versions_fn=parse_versions_section,
        subprocess_run_fn=subprocess.run,
    )


def evaluate_conformance(
    *,
    stock_modeset_ko: str,
    stock_drm_ko: str,
    stock_nv_ko: str,
    stock_nv_def: set[str],
    stock_ms_def: set[str],
    stock_ms_und: set[str],
    stock_drm_und: set[str],
    stock_ms_crcs: dict[str, str] | None,
    stock_drm_crcs: dict[str, str] | None,
    combined_symvers: dict[str, str],
    combined_def: set[str],
    bridge_und: set[str],
    bridge_modvers: dict[str, str] | None,
    nv_rs_symvers: dict[str, str],
    rust_def: set[str],
    reference_driver_version: str = "",
    stock_nvidia_version: str = "",
    skipped_exact_gate: bool = False,
    allowed_crc_differences: frozenset[str] = frozenset(),
    stock_modeset_symvers: dict[str, str] | None = None,
    require_stock_pair_check: bool = False,
) -> dict:
    required_from_nvidia = sorted((stock_ms_und | stock_drm_und) & stock_nv_def)
    drm_from_modeset = sorted(stock_drm_und & stock_ms_def)

    modversions_inputs = (
        ("stock_modeset", stock_ms_crcs),
        ("stock_drm", stock_drm_crcs),
        ("bridge", bridge_modvers),
    )
    modversions_flags = tuple(crcs is not None for _, crcs in modversions_inputs)
    modversions_enabled = all(modversions_flags)
    modversions_mismatch = any(modversions_flags) and not modversions_enabled
    missing_modversions_inputs = (
        [name for name, crcs in modversions_inputs if crcs is None]
        if modversions_mismatch
        else []
    )

    stock_required_crcs = {}
    crc_mismatches = []
    for consumer, imports, crcs in (
        ("stock_drm", stock_drm_und, stock_drm_crcs),
        ("stock_modeset", stock_ms_und, stock_ms_crcs),
    ):
        if crcs is None or bridge_modvers is None:
            continue
        for symbol in sorted(imports & stock_nv_def):
            stock_crc = crcs.get(symbol)
            bridge_crc = combined_symvers.get(symbol)
            if stock_crc is not None:
                stock_required_crcs[symbol] = stock_crc
            if not modversions_enabled and (stock_crc is None or bridge_crc is None):
                continue
            if stock_crc is None or stock_crc != bridge_crc:
                crc_mismatches.append({
                    "symbol": symbol, "consumer": consumer, "stock_crc": stock_crc, "bridge_crc": bridge_crc,
                })

    missing_bridge_exports = [
        s for s in required_from_nvidia if s not in combined_symvers or s not in combined_def
    ]

    bridge_nv_rs_imports = sorted(s for s in bridge_und if s.startswith("nv_rs_modeset_"))
    missing_rust_defs = [s for s in bridge_nv_rs_imports if s not in rust_def]
    missing_nv_rs_exports = [s for s in bridge_nv_rs_imports if s not in nv_rs_symvers]
    if bridge_modvers is not None:
        bridge_to_nv_rs_crc_mismatches = [
            {"symbol": s, "bridge_crc": bridge_modvers.get(s), "nv_rs_crc": nv_rs_symvers.get(s)}
            for s in bridge_nv_rs_imports
            if bridge_modvers.get(s) != nv_rs_symvers.get(s)
        ]
    elif modversions_mismatch:
        bridge_to_nv_rs_crc_mismatches = [
            {"symbol": s, "bridge_crc": None, "nv_rs_crc": nv_rs_symvers.get(s)}
            for s in bridge_nv_rs_imports
        ]
    else:
        bridge_to_nv_rs_crc_mismatches = []

    nv_rs_direct_collisions = sorted(s for s in nv_rs_symvers if s in required_from_nvidia)

    allowed_crc_mismatches = []
    unexpected_crc_mismatches = []
    for mismatch in crc_mismatches:
        if (mismatch["symbol"] in allowed_crc_differences
                and mismatch["stock_crc"] is not None and mismatch["bridge_crc"] is not None):
            allowed_crc_mismatches.append(mismatch)
        else:
            unexpected_crc_mismatches.append(mismatch)
    stock_pair_checked = stock_modeset_symvers is not None and stock_drm_crcs is not None
    stock_pair_crc_mismatches = []
    if stock_modeset_symvers is not None and stock_drm_crcs is not None:
        stock_pair_crc_mismatches = [
            {
                "symbol": symbol,
                "drm_import_crc": stock_drm_crcs.get(symbol),
                "modeset_export_crc": stock_modeset_symvers.get(symbol),
            }
            for symbol in drm_from_modeset
            if symbol.startswith("nvKmsKapi")
            and (
                symbol not in stock_drm_crcs
                or symbol not in stock_modeset_symvers
                or stock_drm_crcs[symbol] != stock_modeset_symvers[symbol]
            )
        ]
    exact_checks = {
        "stock_required_nvidia_symbol_count_nonzero": len(required_from_nvidia) > 0,
        "all_stock_modeset_drm_nvidia_symbols_exported_by_bridge": len(missing_bridge_exports) == 0,
        "all_stock_modeset_drm_modversions_crcs_match": (not modversions_mismatch) and not unexpected_crc_mismatches,
    }
    internal_checks = {
        "stock_drm_modeset_nvkmskapi_crcs_match": (
            (not stock_pair_crc_mismatches)
            and (stock_pair_checked or not require_stock_pair_check)
        ),
        "all_bridge_rust_ffi_handlers_linked_and_exported": (
            len(bridge_nv_rs_imports) == BRIDGE_RUST_FFI_COUNT
            and len(missing_rust_defs) == 0
            and len(missing_nv_rs_exports) == 0
        ),
        "bridge_to_nvidia_rs_modversions_crcs_match": (not modversions_mismatch) and len(bridge_to_nv_rs_crc_mismatches) == 0,
        "no_direct_nvidia_get_rm_ops_collision_in_nvidia_rs": len(nv_rs_direct_collisions) == 0,
    }
    checks = {**exact_checks, **internal_checks}
    passed = all(internal_checks.values()) if skipped_exact_gate else all(checks.values())

    return {
        "passed": passed,
        "modversions_enabled": modversions_enabled,
        "reference_driver_version": reference_driver_version,
        "stock_nvidia_version": stock_nvidia_version,
        "skipped_exact_gate": skipped_exact_gate,
        "stock_modeset_ko": stock_modeset_ko,
        "stock_drm_ko": stock_drm_ko,
        "stock_nvidia_ko": stock_nv_ko,
        "required_from_nvidia": required_from_nvidia,
        "drm_from_modeset": drm_from_modeset,
        "allowed_crc_differences": sorted(allowed_crc_differences),
        "allowed_crc_mismatches": allowed_crc_mismatches,
        "unexpected_crc_mismatches": unexpected_crc_mismatches,
        "stock_drm_modeset_nvkmskapi_checked": stock_pair_checked,
        "stock_drm_modeset_nvkmskapi_crc_mismatches": stock_pair_crc_mismatches,
        "required_symbol_count": len(required_from_nvidia),
        "bridge_exported_count": len(required_from_nvidia) - len(missing_bridge_exports),
        "exact_crc_match_count": (
            len(required_from_nvidia) - len({m["symbol"] for m in crc_mismatches}) if modversions_enabled else 0
        ),
        "rust_ffi_backing_count": len(bridge_nv_rs_imports),
        "symbol_crcs": {
            s: {
                "stock": stock_required_crcs.get(s) if modversions_enabled else None,
                "bridge": combined_symvers.get(s) if modversions_enabled else None,
            }
            for s in required_from_nvidia
        },
        "checks": checks,
        "missing_bridge_exports": missing_bridge_exports,
        "missing_modversions_inputs": missing_modversions_inputs,
        "crc_mismatches": crc_mismatches,
        "missing_rust_defs": missing_rust_defs,
        "missing_nv_rs_exports": missing_nv_rs_exports,
        "bridge_to_nv_rs_crc_mismatches": bridge_to_nv_rs_crc_mismatches,
        "nv_rs_direct_collisions": nv_rs_direct_collisions,
    }


def stock_module(explicit: str | None, env: str, module: str) -> Path:
    return stock_abi.stock_module(explicit, env, module, run=run, find_tool=find_tool)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--stock-modeset-ko",
        help="stock nvidia-modeset.ko to compare against (default: modinfo -n nvidia-modeset)",
    )
    parser.add_argument(
        "--stock-drm-ko",
        help="stock nvidia-drm.ko to compare against (default: modinfo -n nvidia-drm)",
    )
    parser.add_argument(
        "--stock-nvidia-ko",
        help="stock nvidia.ko that provides the RM ops (default: modinfo -n nvidia)",
    )
    parser.add_argument(
        "--target-stock-abi",
        help=(
            "stock release to conform to: 580, 620 or a full release such as 620.73.04 "
            f"(default: ${stock_abi.ENV}); makes the exact gate mandatory"
        ),
    )
    parser.add_argument(
        "--release",
        help=(
            "release the bridge must be built for (NV_RS_MODESET_RELEASE): checked against the "
            "bridge's MODULE_VERSION, which is the release used (default: that version)"
        ),
    )
    parser.add_argument(
        "--report",
        help="report path (default: reports/modeset-symbol-conformance.json)",
    )
    parser.add_argument(
        "--stock-symvers",
        help=(
            "stock Module.symvers used to cross-check the stock nvidia-drm.ko <- "
            "nvidia-modeset.ko nvKmsKapi* CRCs (default: Module.symvers next to the "
            "stock modules, when present)"
        ),
    )
    parser.add_argument(
        "--allow-crc-difference",
        action="append",
        default=[],
        metavar="SYMBOL",
        help=(
            "stock symbol whose CONFIG_MODVERSIONS CRC is known to differ because the "
            "stock tree is a different driver version (repeatable)"
        ),
    )
    args = parser.parse_args()

    report_out = Path(args.report) if args.report else REPORT_OUT
    # The modeset bridge also serves the driver profiles' releases (e.g. 615.71.09), which the UVM bridge does not.
    target = stock_abi.target_abi(args.target_stock_abi, stock_abi.modeset_majors(PROFILE_DIR))

    for p in (RUST_OBJ, NVIDIA_RS_KO, NVIDIA_RS_SYMVERS, BRIDGE_KO, BRIDGE_SYMVERS):
        if not p.exists():
            print(f"ERROR: missing build artifact: {p}", file=sys.stderr)
            return 2

    modinfo_bin = find_tool("modinfo")
    stock_modeset_ko = stock_module(
        args.stock_modeset_ko, "NV_RS_STOCK_MODESET_KO", "nvidia-modeset"
    )
    stock_drm_ko = stock_module(args.stock_drm_ko, "NV_RS_STOCK_DRM_KO", "nvidia-drm")
    stock_nv_ko = stock_module(args.stock_nvidia_ko, "NV_RS_STOCK_NVIDIA_KO", "nvidia")
    for p in (stock_modeset_ko, stock_drm_ko, stock_nv_ko):
        if not p.exists():
            print(f"ERROR: missing stock module: {p}", file=sys.stderr)
            return 2
    # The release the bridge was built for is the one it carries (NV_RS_MODESET_RELEASE as its MODULE_VERSION), not
    # what the caller says: a `--release` that names another one is refused, so the report never vouches for a bridge
    # of the other form (without CONFIG_MODVERSIONS no CRC would tell them apart).
    bridge_version = run(modinfo_bin, "-F", "version", str(BRIDGE_KO)).strip()
    if not bridge_version:
        print(f"ERROR: the bridge {BRIDGE_KO} carries no version (MODULE_VERSION)", file=sys.stderr)
        return 2
    if args.release and bridge_version != args.release:
        print(
            f"ERROR: the bridge is built for {bridge_version} but --release names {args.release}",
            file=sys.stderr,
        )
        return 2
    reference_version = bridge_version
    stock_nvidia_version = run(modinfo_bin, "-F", "version", str(stock_nv_ko)).strip()
    stock_abi.require_stock_release(target, stock_nvidia_version)
    if target is not None and not stock_abi.matches(target, reference_version):
        print(
            f"ERROR: the bridge is built for {reference_version} but the target stock ABI is {target}",
            file=sys.stderr,
        )
        return 2
    # Both releases inside the target major is not enough: stock nvidia-modeset.ko accepts only its own exact
    # release in the RM ops handshake, so a bridge built and labelled for another patch release of the same major
    # would pass the symbol and CRC checks here and still be refused at load.
    if target is not None and stock_nvidia_version != reference_version:
        print(
            f"ERROR: the bridge is built for {reference_version} but the stock nvidia.ko is "
            f"{stock_nvidia_version or 'of unknown version'} (target stock ABI {target}); stock modules accept "
            "only their exact release, so build the bridge for it (NV_RS_MODESET_RELEASE=<stock release>) "
            "or name that release as the target",
            file=sys.stderr,
        )
        return 2
    # The stock nvidia-modeset.ko is the RM ops consumer and is selected on its own (flag or environment): it is held
    # to the bridge's release too, so a report never passes for a set mixing releases.
    stock_modeset_version = run(modinfo_bin, "-F", "version", str(stock_modeset_ko)).strip()
    if target is not None and stock_modeset_version != reference_version:
        print(
            f"ERROR: the bridge is built for {reference_version} but the stock nvidia-modeset.ko is "
            f"{stock_modeset_version or 'of unknown version'} (target stock ABI {target}); it accepts only its own "
            "release in the RM ops handshake",
            file=sys.stderr,
        )
        return 2
    strict_conformance = (
        target is not None
        or os.environ.get("NV_RS_STRICT_CONFORMANCE") == "1"
        or bool(args.stock_modeset_ko or args.stock_drm_ko or args.stock_nvidia_ko or args.stock_symvers)
        or any(os.environ.get(key) for key in (
            "NV_RS_STOCK_MODESET_KO", "NV_RS_STOCK_DRM_KO", "NV_RS_STOCK_NVIDIA_KO",
        ))
        or bool(args.allow_crc_difference)
    )
    skipped_exact_gate = bool(
        not strict_conformance
        and reference_version
        and stock_nvidia_version
        and stock_nvidia_version != reference_version
    )

    stock_nv_def, _ = parse_elf_symbols(stock_nv_ko)
    stock_ms_def, stock_ms_und = parse_elf_symbols(stock_modeset_ko)
    _, stock_drm_und = parse_elf_symbols(stock_drm_ko)

    stock_ms_crcs = parse_modversions(stock_modeset_ko)
    stock_drm_crcs = parse_modversions(stock_drm_ko)

    bridge_symvers = parse_symvers(BRIDGE_SYMVERS)
    bridge_def, bridge_und = parse_elf_symbols(BRIDGE_KO)
    bridge_modvers = parse_modversions(BRIDGE_KO)

    # Shared kernel-compat helpers (e.g. nv_vma_start_write on Linux 7.0) are
    # exported once by nvidia_rs_uvm_bridge.ko so both bridge modules can be
    # loaded simultaneously without duplicate symbol collisions.
    combined_symvers = dict(bridge_symvers)
    combined_def = set(bridge_def)
    if UVM_BRIDGE_SYMVERS.exists() and UVM_BRIDGE_KO.exists():
        uvm_symvers = parse_symvers(UVM_BRIDGE_SYMVERS)
        uvm_def, _ = parse_elf_symbols(UVM_BRIDGE_KO)
        for sym, crc in uvm_symvers.items():
            if sym not in combined_symvers and not sym.startswith("nvUvmInterface"):
                combined_symvers[sym] = crc
        for sym in uvm_def:
            if not sym.startswith("nvUvmInterface"):
                combined_def.add(sym)

    nv_rs_symvers = parse_symvers(NVIDIA_RS_SYMVERS)
    rust_def, _ = parse_elf_symbols(RUST_OBJ)

    stock_symvers_path = (
        Path(args.stock_symvers) if args.stock_symvers
        else stock_modeset_ko.parent / "Module.symvers"
    )
    if args.stock_symvers and not stock_symvers_path.is_file():
        print(f"ERROR: missing stock symbol versions: {stock_symvers_path}", file=sys.stderr)
        return 2
    stock_modeset_symvers = parse_symvers(stock_symvers_path) if stock_symvers_path.is_file() else None

    report = evaluate_conformance(
        stock_modeset_ko=str(stock_modeset_ko),
        stock_drm_ko=str(stock_drm_ko),
        stock_nv_ko=str(stock_nv_ko),
        stock_nv_def=stock_nv_def,
        stock_ms_def=stock_ms_def,
        stock_ms_und=stock_ms_und,
        stock_drm_und=stock_drm_und,
        stock_ms_crcs=stock_ms_crcs,
        stock_drm_crcs=stock_drm_crcs,
        combined_symvers=combined_symvers,
        combined_def=combined_def,
        bridge_und=bridge_und,
        bridge_modvers=bridge_modvers,
        nv_rs_symvers=nv_rs_symvers,
        rust_def=rust_def,
        reference_driver_version=reference_version,
        stock_nvidia_version=stock_nvidia_version,
        skipped_exact_gate=skipped_exact_gate,
        allowed_crc_differences=frozenset(args.allow_crc_difference),
        stock_modeset_symvers=stock_modeset_symvers,
        require_stock_pair_check=bool(args.stock_symvers),
    )
    report["stock_symvers"] = str(stock_symvers_path) if stock_modeset_symvers is not None else None
    passed = report["passed"]
    if skipped_exact_gate:
        print(
            f"NOTE: stock nvidia.ko is {stock_nvidia_version} (reference is {reference_version}); "
            f"skipping exact stock symbol/CRC gate (measured {report['exact_crc_match_count']}/{report['required_symbol_count']} CRC matches); "
            "internal bridge <-> nvidia_rs.ko wiring checks still enforced.",
            file=sys.stderr,
        )
    report_out.parent.mkdir(parents=True, exist_ok=True)
    report_out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({
        "passed": passed,
        "modversions_enabled": report["modversions_enabled"],
        "reference_driver_version": reference_version,
        "stock_nvidia_version": stock_nvidia_version,
        "skipped_exact_gate": skipped_exact_gate,
        "required_symbols": report["required_symbol_count"],
        "exact_crc_matches": report["exact_crc_match_count"],
        "rust_ffi_backing": report["rust_ffi_backing_count"],
        "symbol_crcs": report["symbol_crcs"],
        "checks": report["checks"],
    }))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
