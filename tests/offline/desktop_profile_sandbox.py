"""bwrap arguments that give the desktop scripts in a sandbox the checkout's driver profile registry.

tools/desktop_release.sh lists the compiled-in profiles (nv_rs_profile_releases) with tools/driver_profile.py next
to itself and src/nvidia/src/profile{,.rs} beside tools/. A test that copies the scripts to /work/tools binds these
read-only at the same places below /work, so a driver profile release such as 615.71.09 is accepted as it is from
the checkout."""
import modulefinder
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools"
OFFLINE = ROOT / "tests/offline"
PROFILE = ROOT / "src/nvidia/src/profile"


def registry_modules():
    """tools/driver_profile.py and the tools/ and tests/offline/ modules it imports."""
    finder = modulefinder.ModuleFinder(path=[str(TOOLS), str(OFFLINE)])
    finder.run_script(str(TOOLS / "driver_profile.py"))
    found = {Path(m.__file__) for m in finder.modules.values() if m.__file__ and Path(m.__file__).parent in (TOOLS, OFFLINE)}
    return sorted(found | {TOOLS / "driver_profile.py"})


def profile_registry_binds(at="/work"):
    """The bwrap arguments; they follow the bind of AT, so the files land inside it."""
    args = []
    for path in registry_modules():
        args += ["--ro-bind", str(path), f"{at}/{path.relative_to(ROOT)}"]
    return args + ["--ro-bind", str(PROFILE), f"{at}/src/nvidia/src/profile",
                   "--ro-bind", str(PROFILE.with_suffix(".rs")), f"{at}/src/nvidia/src/profile.rs"]
