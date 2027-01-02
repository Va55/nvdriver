#!/bin/sh
# Development mode for nvidia_rs: device nodes root-only, so the module can be reloaded.
#
#   sh tools/dev_mode.sh on       install the rule; takes effect when the nodes are next created
#   sh tools/dev_mode.sh off      remove it and give the nodes back to the seat user
#   sh tools/dev_mode.sh status
set -eu
cd "$(dirname "$0")/.."
RULE=/etc/udev/rules.d/62-nvdriver-dev.rules
SRC_RULE=packaging/arch/62-nvdriver-dev.rules

if [ "$#" -gt 1 ]; then
    echo "usage: $0 on|off|status" >&2
    exit 2
fi

case "${1:-status}" in
on)
    [ -f "$SRC_RULE" ] || { echo "missing udev rule: $SRC_RULE" >&2; exit 1; }
    sudo install -m 644 "$SRC_RULE" "$RULE"
    sudo udevadm control --reload
    echo "development mode on (nodes become root-only at the next module load or boot)"
    ;;
off)
    sudo rm -f "$RULE"
    sudo udevadm control --reload
    for n in /sys/class/misc/nvidia-rs-rmapi-ctl /sys/class/misc/nvidia-rs-rmapi-gpu[0-9]* \
        /sys/class/nvidia-rs-compat/nvidia-rs-rmapi-gpu[0-9]* \
        /sys/class/misc/nvidia-rs-uvm /sys/class/nvidia-rs-compat/nvidia-rs-uvm; do
        if [ -e "$n" ]; then
            sudo udevadm trigger --action=add "$n"
        fi
    done
    sudo udevadm settle
    echo "development mode off"
    ;;
status)
    if [ ! -e "$RULE" ]; then
        echo "development mode: off"
    elif cmp -s "$SRC_RULE" "$RULE"; then
        echo "development mode: on"
    else
        echo "development mode: the installed rule is not this tree's; run: sh tools/dev_mode.sh on"
    fi
    ls -l /dev/nvidia-rs-rmapi-ctl /dev/nvidia-rs-rmapi-gpu[0-9]* /dev/nvidia-rs-uvm 2>/dev/null || true
    ;;
*)
    echo "usage: $0 on|off|status" >&2
    exit 2
    ;;
esac
