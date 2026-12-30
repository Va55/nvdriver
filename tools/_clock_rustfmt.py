"""Resolve a pinned clock generator formatter after rustup and PATH miss."""
import os
from pathlib import Path


def pinned_rustfmt(channel: str) -> Path:
    override = os.environ.get("RUSTUP_HOME")
    home = Path(override) if override is not None else Path.home() / ".rustup"
    return home / "toolchains" / f"{channel}-x86_64-unknown-linux-gnu/bin/rustfmt"
