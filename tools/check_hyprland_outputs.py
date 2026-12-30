"""Read active Hyprland outputs from stdin and compare to an optional saved layout.

Save a reference in the logged-in session, without monitor serials or window data:
    hyprctl -j monitors | python3 tools/check_hyprland_outputs.py > layout.json
Add --save-modes to include the advertised modes on every active output.
Each availableModes list in the reference requires those exact labels on
the same output. Extra modes are allowed. Omit the list to check only
the active layout on that output, including with older Hyprland versions.

On the test boot pass DESKTOP_COMPOSITOR=hyprland and EXPECTED_HYPRLAND_LAYOUT=layout.json
to verify_desktop_acceptance.sh. Snapshots include currentFormat and
colorManagementPreset when Hyprland reports them. Only fields present in the
saved layout constrain color. This checks compositor state only. It cannot
verify link bit depth, physical panel output or the GPU rendering an application.
"""

import argparse
from decimal import Decimal
import json
import math
from pathlib import Path
import sys


def active_layout(data):
    if not isinstance(data, list) or not data:
        raise ValueError("expected a nonempty array of active outputs")
    outputs = {}
    for entry in data:
        if not isinstance(entry, dict):
            raise ValueError("expected a monitor object")
        name = entry.get("name")
        if not isinstance(name, str) or not name.strip() or name in outputs:
            raise ValueError(f"missing or duplicate output name {name!r}")
        if entry.get("disabled") is not False or entry.get("dpmsStatus") is not True:
            raise ValueError(f"{name}: output not active and powered on")
        output = {"name": name, "disabled": False, "dpmsStatus": True}
        for field in ("x", "y", "width", "height", "transform"):
            value = entry.get(field)
            if (type(value) is not int or (field in ("width", "height") and value <= 0)
                    or (field == "transform" and value not in range(8))):
                raise ValueError(f"{name}: invalid {field}")
            output[field] = value
        for field in ("scale", "refreshRate"):
            value = entry.get(field)
            if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
                raise ValueError(f"{name}: invalid {field}")
            output[field] = value
        for field in ("currentFormat", "colorManagementPreset"):
            if field in entry:
                value = entry[field]
                if not isinstance(value, str) or not value.strip():
                    raise ValueError(f"{name}: invalid {field}")
                output[field] = value
        outputs[name] = output

    # Hyprland can translate the entire canvas when another output disappears.
    for axis in ("x", "y"):
        origin = min(output[axis] for output in outputs.values())
        for output in outputs.values():
            output[axis] -= origin
    return outputs


def compare(actual, expected):
    if actual.keys() != expected.keys():
        raise ValueError(f"expected outputs {sorted(expected)}, got {sorted(actual)}")
    for name, output in actual.items():
        for key, want in expected[name].items():
            if key not in output:
                raise ValueError(f"{name}: missing {key}")
            value = output[key]
            if key == "refreshRate" and abs(Decimal(str(value)) - Decimal(str(want))) <= Decimal("0.01"):
                continue
            if value != want:
                raise ValueError(f"{name}: expected {key} {want}, got {value}")


def advertised_modes(entry):
    modes = entry.get("availableModes")
    if (not isinstance(modes, list) or not modes
            or any(not isinstance(mode, str) or not mode.strip() for mode in modes)):
        raise ValueError(f"{entry['name']}: missing or invalid availableModes")
    return set(modes)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--save-modes", action="store_true", help="include advertised modes in the snapshot")
    parser.add_argument("--expect", type=Path, help="a saved baseline or hyprctl -j monitors JSON")
    args = parser.parse_args()
    try:
        monitors = json.load(sys.stdin)
        actual = active_layout(monitors)
        required = {}
        if args.expect:
            baseline = json.loads(args.expect.read_text(encoding="utf-8"))
            compare(actual, active_layout(baseline))
            required = {entry["name"]: advertised_modes(entry) for entry in baseline if "availableModes" in entry}

        # A display can lose high-refresh alternatives without changing its active mode.
        for entry in monitors:
            name = entry["name"]
            if args.save_modes or name in required:
                modes = advertised_modes(entry)
                missing = required.get(name, set()) - modes
                if missing:
                    raise ValueError(f"{name}: missing advertised modes {sorted(missing)}")
                if args.save_modes:
                    actual[name]["availableModes"] = sorted(modes)
    except (ValueError, OSError, OverflowError) as error:
        print(f"Hyprland output check: {error}", file=sys.stderr)
        return 1
    print(json.dumps([actual[name] for name in sorted(actual)], indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
