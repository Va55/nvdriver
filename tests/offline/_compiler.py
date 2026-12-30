"""Compiler command for offline C probes."""

import os
import shlex


def cc_cmd() -> list[str]:
    cc = os.environ.get("CC", "cc")
    if os.path.isfile(cc):
        return [cc]
    return shlex.split(cc) or ["cc"]
