#!/bin/sh
# Replaces the loaded nvidia_rs with a fresh build, without a reboot.
#
#   NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh [path/to/nvidia_rs.ko] [extra module parameters...]
#
# NV_RS_DEV_RELOAD_BDF is required and names the only GPU this script may unbind; it also becomes
# pci_target. Nothing else is bound or reset. Extra parameters are passed to insmod as given
# (for example dyndbg=+p, which needs CONFIG_DYNAMIC_DEBUG).
#
# Needs development mode (tools/dev_mode.sh on): any process holding a node pins the module.
# The runtime thread keeps a module reference while a GPU is bound, so the script first
# unbinds the GPU from nvidia_rs (the driver's own remove/teardown path) and then rmmods.
# Only pci_target and runtime_engines are defaulted (modprobe.d is not read); pass overrides as
# arguments, with or without a leading module path. An enabled UVM sysfs alias is carried over.
# A wedged GSP-RM makes unbind/rmmod wait forever; the script then reports it and leaves
# the stuck command behind.
# Exit 3 specifically reports failed udev settling after replacement and alias restoration.
# Exit 4 comes from tools/dev_health.sh post: the module loaded but /dev/nvidiactl or /dev/nvidia0
# does not exist (no 70-nvdriver.rules / nvdriver-devnodes.service). Bind the nodes and rerun the
# health check; no reload retry is needed.
# Staged ELF modules (section table and symbol table) are validated with readelf before
# teardown, and their ABI via tools/check_module_pair.py (requires python3).
# nvidia_rs.ko imports from nvidia_rs_dma_retention.ko, which has to lie next to it. That helper is replaced
# too, unless it holds a retained PCI claim: then it stays and the new core uses the loaded one. So the new core
# is checked against both before teardown, and a loaded helper whose file is gone makes the script refuse.
# A kernel without CONFIG_MODULE_SRCVERSION_ALL does not say which helper is loaded: the script then only goes on
# while no claim is held, and stops after the unload if the teardown left one.
# It takes the lock of the GPU tools itself. A command that is left behind keeps other runs away until it is over.
set -u
cd "$(dirname "$0")/.." || exit 2
. tools/dev_reload_device.sh
[ "${1:-}" != --lock-held ] || { echo "refusing: --lock-held is only for tools/dev_reload_locked.sh, which this script starts" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || {
    echo "refusing: python3 is needed for the lock, staged nv_rs_* symbols and modversion CRCs; no reload attempted" >&2
    exit 1
}
# Two runs must not race teardown, rollback or module loads, nor meet another tool that uses the GPU. So the reload is
# in tools/dev_reload_locked.sh, always under the lock of dual_gpu_parity.py and gpu_binding.py. This is the only way to
# start it.
exec python3 tools/with_host_lock.py sh tools/dev_reload_locked.sh --lock-held "$@"
