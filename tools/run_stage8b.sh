#!/bin/sh
# Safe Stage 8B hardware runner for native-hello on Tesla V100 0000:b3:00.0 via nvidia_rs.
# Enforces AGENTS.md machine-safety gates:
#   1. Refuses to start after a kernel oops, with a D-state nvidia/nv_open_q task, or when it cannot tell
#      (gpu_binding.py), and looks again before and after the post-run baseline.
#   2. Runs pre-run stock CUDA baseline (timeout 20s).
#   3. Releases 0000:b3:00.0, loads nvidia_rs.ko (pci_target=0000:b3:00.0 runtime_engines=1),
#      binds 0000:b3:00.0, and executes native-hello in a private mount namespace.
#   4. Unbinds 0000:b3:00.0 before rmmod nvidia_rs and captures dmesg.
#   5. Clean-unload safety gate: refuses to rebind stock nvidia if GR unload timed out
#      (bringup note 4752001a 00000065), preventing stock nv_queue D-state hangs. A run that was stopped before
#      anything opened the GPU has no such note; the open_trace lines of the driver have to show that then.
#      A workload that timed out ends the run here too: no rebind and no baseline.
#   6. Restores 0000:b3:00.0 to stock nvidia and runs post-run stock CUDA baseline.
#
# It holds the lock of gpu_binding.py and dual_gpu_parity.py from the first check to the restore, and always takes it
# itself: tools/run_stage8b_locked.sh is the run, this is the only way to start it.
set -eu
exec python3 tools/with_host_lock.py sh tools/run_stage8b_locked.sh --lock-held "$@"
