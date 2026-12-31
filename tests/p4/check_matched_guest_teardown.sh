#!/bin/sh
# Exercise the matched guest's cleanup verdict in an isolated sandbox without
# touching real host /proc, /sys, or privileged system commands.
set -eu

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
eval "$(sed -n '/^cleanup() {$/,/^}$/p' "$script_dir/matched_guest_init.sh")"

tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
: > "$tmp/modules"
: > "$tmp/mounts"
mkdir -p "$tmp/pci"

# Stub every privileged command so host-side tests can never invoke them.
poweroff() { return 99; }; reboot() { return 99; }; halt() { return 99; }
sync() { return 99; }; insmod() { return 99; }; mount() { return 99; }; mknod() { return 99; }
rmmod() { printf 'rmmod:%s\n' "$*" >> "$tmp/log"; return "${rmmod_rc:-99}"; }
umount() { printf 'umount:%s\n' "$*" >> "$tmp/log"; return 1; }
step() {
    printf 'step:%s:%s\n' "$1" "$2" >> "$tmp/log"
    shift 2
    "$@"
}
dmesg() { [ "${dmesg_rc:-0}" -eq 0 ] || return "$dmesg_rc"; printf '%s\n' "$diagnostic"; }

bdf=
P4_PROC_MODULES="$tmp/modules" P4_PROC_MOUNTS="$tmp/mounts" P4_SYS_PCI="$tmp/pci"
export P4_PROC_MODULES P4_PROC_MOUNTS P4_SYS_PCI

expect_teardown() {
    expected=$1
    diagnostic=$2
    status=0
    receipt=$(cleanup) || status=$?
    if [ "$status" != "$expected" ] || [ "$receipt" != "P4_TEARDOWN_EXIT=$expected" ]; then
        printf 'Unexpected teardown status %s and receipt [%s] for [%s]\n' \
            "$status" "$receipt" "$diagnostic" >&2
        return 1
    fi
}

expect_teardown 0 'nvidia_rs: module unloaded'
expect_teardown 1 'nvidia_rs: runtime worker teardown failed (-5); GPU session quarantined'
expect_teardown 1 'runtime worker teardown reported error during remove (-5)'
expect_teardown 1 'nvidia_rs: retaining GP104 DMA mappings after an unverified stop'
expect_teardown 1 'Devinit DMA drain failed'
expect_teardown 1 'BUG: unable to handle page fault'

# A lingering loaded module must run bounded umounts via step, continue to rmmod, and fail teardown.
: > "$tmp/log"
printf 'nvidia_rs 16384 0 - Live 0x0\n' > "$tmp/modules"
printf 'tmpfs /sys/module tmpfs rw 0 0\ntmpfs /dev/nvidiactl tmpfs rw 0 0\n' > "$tmp/mounts"
expect_teardown 1 'nvidia_rs: module unloaded'
grep -qx 'step:umount-module:10' "$tmp/log"
grep -qx 'step:umount-nvidiactl:10' "$tmp/log"
grep -qx 'step:rust-rmmod:12' "$tmp/log"
: > "$tmp/mounts"
rmmod_rc=0 expect_teardown 1 'nvidia_rs: module unloaded'
: > "$tmp/modules"; : > "$tmp/mounts"

# The helper goes after nvidia_rs. When it stays, as with a retained PCI claim, the teardown failed.
: > "$tmp/log"
printf 'nvidia_rs_dma_retention 16384 1 nvidia_rs, Live 0x0\nnvidia_rs 16384 0 - Live 0x0\n' > "$tmp/modules"
(rmmod() { printf 'rmmod:%s\n' "$*" >> "$tmp/log"; sed -i "/^$1 /d" "$tmp/modules"; }; expect_teardown 0 'nvidia_rs: module unloaded')
[ "$(grep '^rmmod:' "$tmp/log" | tr '\n' ' ')" = 'rmmod:nvidia_rs rmmod:nvidia_rs_dma_retention ' ]
printf 'nvidia_rs_dma_retention 16384 1 - Live 0x0\n' > "$tmp/modules"
expect_teardown 1 'nvidia_rs: module unloaded'
rmmod_rc=0 expect_teardown 1 'nvidia_rs: module unloaded'
: > "$tmp/modules"

# Missing/unreadable module list, failing dmesg, or dmesg grep filter error must fail closed.
P4_PROC_MODULES="$tmp/missing" expect_teardown 1 'nvidia_rs: module unloaded'
dmesg_rc=1 expect_teardown 1 'nvidia_rs: module unloaded'
dmesg_rc=0
(grep() { [ "${1:-}" = "-Eiq" ] && return 2; command grep "$@"; }; expect_teardown 1 'nvidia_rs: runtime worker teardown failed (-5); GPU session quarantined')
(printf 'nvidia_rs 16384 0 - Live 0x0\n' > "$tmp/modules"; printf 'tmpfs /sys/module tmpfs rw 0 0\n' > "$tmp/mounts"; grep() { [ "${2:-}" = " /sys/module " ] && return 2; command grep "$@"; }; rmmod() { : > "$tmp/modules"; }; expect_teardown 1 'nvidia_rs: module unloaded'; test ! -s "$tmp/modules")

# A still-bound PCI device must fail teardown even when modules and dmesg look clean.
mkdir -p "$tmp/pci/devices/0000:01:00.0"
: > "$tmp/pci/devices/0000:01:00.0/driver"
bdf=0000:01:00.0
expect_teardown 1 'nvidia_rs: module unloaded'
bdf=

# Running cleanup against default host paths outside PID 1 must fail closed.
if (unset P4_PROC_MODULES P4_PROC_MOUNTS P4_SYS_PCI; diagnostic=''; cleanup >/dev/null 2>&1); then
    printf 'Expected cleanup to refuse default host paths outside PID 1\n' >&2
    exit 1
fi
