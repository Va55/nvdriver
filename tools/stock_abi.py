"""Target stock-driver ABI selection shared by the bridge conformance checks.

`--target-stock-abi` / `NV_RS_TARGET_STOCK_ABI` accepts a release major (`580`, `620`) or a
full release (`620.73.04`).  580.178.04 stays the parity reference (`version.mk`); 620 is
supported alongside it.  Setting a target makes the exact stock symbol/CRC gate mandatory
(it is never skipped for a release mismatch) and refuses a stock tree of another release.
The modeset check also accepts the majors of the compiled-in driver profiles (`modeset_majors`,
e.g. `615.71.09`); the UVM check keeps `UVM_SYMBOL_COUNT`'s.
"""
from __future__ import annotations

from collections.abc import Callable, Iterable
import os
from pathlib import Path
import subprocess

ENV = "NV_RS_TARGET_STOCK_ABI"
# nvUvmInterface* symbols stock nvidia-uvm.ko imports from nvidia.ko, per release major.
UVM_SYMBOL_COUNT = {"580": 76, "620": 79}


def target_abi(arg: str | None, majors: Iterable[str] | None = None) -> str | None:
    """The requested target ('580', '620', '620.73.04', ...), argument first, then environment.

    `majors` is the set of release majors the calling check supports; the default is the UVM bridge's
    (`UVM_SYMBOL_COUNT`), and the modeset check passes its own (`modeset_majors`).
    """
    supported = frozenset(UVM_SYMBOL_COUNT if majors is None else majors)
    value = (arg or os.environ.get(ENV) or "").strip()
    if not value:
        return None
    parts = value.split(".")
    major = parts[0]
    if (
        major not in supported
        or len(parts) not in (1, 3)
        or not all(p.isdigit() for p in parts)
    ):
        raise SystemExit(
            f"ERROR: unsupported target stock ABI {value!r}; expected one of "
            f"{', '.join(sorted(supported))} or a full release such as 620.73.04"
        )
    return value


def modeset_majors(profile_dir: Path) -> frozenset[str]:
    """Release majors the modeset bridge can target: the UVM bridge's, and those of the compiled-in driver profiles
    (`src/nvidia/src/profile/v<major>_<minor>_<patch>.rs`), the releases `kernel-open/modeset_bridge/Kbuild` accepts
    for `NV_RS_MODESET_RELEASE`. The UVM bridge's symbol-count policy (`UVM_SYMBOL_COUNT`) is not widened."""
    majors = set(UVM_SYMBOL_COUNT)
    for profile in profile_dir.glob("v*.rs"):
        major = profile.stem[1:].split("_")[0]
        if major.isdigit():
            majors.add(major)
    return frozenset(majors)


def matches(target: str, stock_version: str) -> bool:
    """True when the stock release is the target release or inside the target major."""
    return stock_version == target or stock_version.startswith(target + ".")


def require_stock_release(target: str | None, stock_version: str) -> None:
    if target is not None and not matches(target, stock_version):
        raise SystemExit(
            f"ERROR: target stock ABI is {target} but the stock nvidia.ko is "
            f"{stock_version or 'of unknown version'}"
        )


def uvm_symbol_count(target: str | None) -> int:
    return UVM_SYMBOL_COUNT[(target or "580").split(".")[0]]


_NVIDIA_DEBIAN_ALIASES = frozenset(
    {"nvidia", "nvidia-uvm", "nvidia-modeset", "nvidia-drm"}
)


def stock_module(explicit: str | None, env: str, module: str, *,
                 run: Callable[..., str], find_tool: Callable[[str], str]) -> Path:
    """Locate the stock module, accepting Debian's nvidia-current names as fallback."""
    if explicit:
        return Path(explicit)
    from_env = os.environ.get(env)
    if from_env:
        return Path(from_env)
    modinfo = find_tool("modinfo")
    tried = [module]
    if module in _NVIDIA_DEBIAN_ALIASES:
        tried.append(module.replace("nvidia", "nvidia-current", 1))
    for name in tried:
        try:
            resolved = run(modinfo, "-n", name).strip()
        except subprocess.CalledProcessError:
            continue
        if resolved:
            return Path(resolved)
    names = " or ".join(f"'{name}'" for name in tried)
    hint = (
        "install the stock NVIDIA kernel modules (do not use --no-kernel-module) "
        f"or set {env} to the path of {module}.ko"
        if module in _NVIDIA_DEBIAN_ALIASES
        else f"set {env} to the path of {module}.ko"
    )
    raise SystemExit(
        f"ERROR: stock kernel module {names} not found via modinfo; {hint}"
    )
