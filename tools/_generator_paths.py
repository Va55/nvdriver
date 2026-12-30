"""Home-relative fallbacks for Rust source generators."""
import os
from pathlib import Path


def cargo_rustfmt() -> str:
    cargo_home = os.environ.get("CARGO_HOME")
    if cargo_home:
        candidate = Path(cargo_home) / "bin/rustfmt"
        if candidate.is_file():
            return str(candidate)
    try:
        candidate = Path.home() / ".cargo/bin/rustfmt"
    except RuntimeError:
        pass
    else:
        if candidate.is_file():
            return str(candidate)
    raise SystemExit("rustfmt not found; set RUSTFMT or add rustfmt to PATH")


def analysis_root() -> Path:
    root = os.environ.get("NV_RS_ANALYSIS_ROOT")
    if root is not None:
        return Path(root)
    try:
        return Path.home() / "nvidia-driver/analysis-580.178.04"
    except RuntimeError:
        raise SystemExit("cannot determine home directory; pass --input or set NV_RS_ANALYSIS_ROOT") from None
