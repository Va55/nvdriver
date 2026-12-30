"""Locate the public 580.178.04 sources for both timeout oracles."""
import os
from pathlib import Path

_REFERENCE = Path("reference/open-gpu-kernel-modules-580.178.04")


def discover_source(relative: Path, explicit=None) -> Path:
    if explicit is not None:
        path = Path(explicit).expanduser()
        return (path / relative if path.is_dir() else path).resolve()

    first = None
    for name in ("NV_RS_OPEN_GPU_SRC", "OPEN_GPU_ROOT", "NV_RS_ANALYSIS_ROOT"):
        value = os.environ.get(name)
        if not value:
            continue
        root = Path(value).expanduser()
        if name == "NV_RS_ANALYSIS_ROOT":
            root /= _REFERENCE
        candidate = root / relative
        if candidate.is_file():
            return candidate.resolve()
        if first is None:
            first = candidate

    # Minimal build containers may have neither HOME nor a passwd entry.
    try:
        home = Path.home()
    except RuntimeError:
        if first is not None:
            return first.resolve()
        raise SystemExit(
            "Cannot locate open-gpu-kernel-modules sources without a home directory "
            "(set NV_RS_OPEN_GPU_SRC, OPEN_GPU_ROOT, NV_RS_ANALYSIS_ROOT, or --source)"
        ) from None

    fallback = home / "nvidia-driver/analysis-580.178.04" / _REFERENCE / relative
    if first is None or fallback.is_file():
        return fallback.resolve()
    # Report the first configured location if all candidates were missing.
    return first.resolve()
