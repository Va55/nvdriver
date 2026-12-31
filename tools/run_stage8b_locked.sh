#!/bin/sh
# The run of tools/run_stage8b.sh, which starts this under the lock of the host. Do not start it by hand.
set -eu

[ "${1:-}" = --lock-held ] || { echo "ABORT: start tools/run_stage8b.sh, which takes the lock of the host"; exit 1; }
shift

# Runs a command or function that a signal must not end, also one to the whole process group. "exit" makes the subshell
# stay until the command is over: sudo closes the descriptor that holds the lock, the subshell keeps it open, also when
# this script is killed. In a pipeline or $() the shell around this one would still end, so those belong into a function.
to_end() {
    (trap '' INT TERM HUP; "$@"; exit $?)
}
# For each command that changes the GPU or a module.
root() {
    to_end sudo "$@"
}
# put TEXT FILE writes to a file of root.
put() {
    root tee "$2" >/dev/null <<END
$1
END
}

# binding ACTION [OPTION ...] is gpu_binding.py for the GPU of this run, under the lock that it holds.
binding() {
    action=$1
    shift
    root python3 tools/gpu_binding.py "$action" "$BDF" --lock-held "$@" >/dev/null
}

# In lower case like sysfs and gpu_binding.py, which refuses anything else than a whole address before the run starts.
BDF="${BDF:-0000:b3:00.0}"
case "$BDF" in
    *"
"*) echo "ABORT: BDF has more than one line"; exit 1 ;;  # $() would drop a line feed at the end
esac
BDF=$(printf '%s\n' "$BDF" | tr ABCDEF abcdef)
OUT_DIR="${OUT_DIR:-target/stage8b}"
TAG="${1:-latest}"
SEED="${SEED:-317866785}"

mkdir -p "$OUT_DIR"
DMESG_OUT="$OUT_DIR/stage8b-${TAG}.dmesg"
STRACE_OUT="$OUT_DIR/stage8b-${TAG}.strace"

# nvidia_rs.ko imports from the helper module, and insmod by path resolves no dependencies.
for ko in kernel-open/nvidia_rs_dma_retention.ko kernel-open/nvidia_rs.ko; do
    [ -f "$ko" ] || { echo "ABORT: $ko is missing, build it first"; exit 1; }
done

# Whether the helper module is not loaded or holds no retained PCI claim. Only while nvidia_rs is not loaded, with to_end.
helper_free() {
    helper=$(python3 tools/dma_retention.py /sys/module/nvidia_rs_dma_retention) && [ "$helper" = free ]
}
echo "=== HEALTH CHECK ==="
echo "tainted=$(cat /proc/sys/kernel/tainted)"
# Refuses after a kernel oops, with a blocked NVIDIA task and when it cannot tell. An unclean unload or a retained PCI claim
# of an earlier run would keep the GPU from going back to stock nvidia.
binding check
echo "HEALTHY"

echo "=== PRE-RUN STOCK BASELINE ==="
timeout 20 target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"

echo "=== STAGE 8B ($TAG) ==="
# The number of the newest record of the kernel log. Without this cutoff an earlier run's note could authorize this
# restore, and nobody could say later whether a record of this run is missing.
LOG_START=$(sudo python3 tools/kernel_log.py --last) || LOG_START=
case "$LOG_START" in
    "" | *[!0-9]*) echo "ABORT: cannot establish where the kernel log starts"; exit 1 ;;
esac
# The GPU counts as dirty from here until a clean unload, so that a run which breaks off leaves the mark.
# This is dirty_sentinel() of gpu_binding.py, whose restore refuses the GPU while the file exists. A reboot clears it.
MARK="/run/nv-rs-dirty-$BDF"
TOKEN=$(cat /proc/sys/kernel/random/uuid)  # in the mark, so that nobody takes the mark of another run for that of this one
# Refuses an nvidia_rs that somebody else loaded meanwhile and a mark without this token, and takes the mark away right
# before the bind.
give_back() {
    binding restore --after-teardown "$TOKEN"
}
# From here on Ctrl-C and the like wait until the GPU is back with stock nvidia or the run has failed.
STOP=
trap 'STOP=130' INT
trap 'STOP=143' TERM
trap 'STOP=129' HUP
binding mark --token "$TOKEN"  # fails when there is a mark, so this one is from this run
binding release || { binding unmark --token "$TOKEN"; exit 1; }
if [ -n "$STOP" ]; then
    give_back
    exit "$STOP"
fi
INSMOD_DONE=0
HELPER_DONE=0
OVERRIDE_DONE=0
# Own copy of the teardown order, on purpose: it is shell and cannot call tools/dma_retention.py for the unload. The
# order is the same as dma_retention.unload() (last loaded first) and the claim check is dma_retention.py's state().
teardown_nvidia_rs() {
    rc=0
    if [ "$INSMOD_DONE" -ne 1 ] && { [ -d /sys/module/nvidia_rs ] || [ -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ]; }; then
        echo "nvidia_rs is loaded, but not by this run; leaving it and $BDF alone"
        return 1
    fi
    if [ "$INSMOD_DONE" -eq 1 ] && [ -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ]; then
        if ! put "$BDF" /sys/bus/pci/drivers/nvidia_rs/unbind; then
            rc=1
        fi
    fi
    if [ "$OVERRIDE_DONE" -eq 1 ]; then
        if ! put "" "/sys/bus/pci/devices/$BDF/driver_override"; then
            rc=1
        else
            OVERRIDE_DONE=0
        fi
    fi
    if [ "$INSMOD_DONE" -eq 1 ] && [ -d /sys/module/nvidia_rs ]; then
        if ! root rmmod nvidia_rs; then
            rc=1
        else
            INSMOD_DONE=0  # the exit trap must not take an nvidia_rs that somebody else loads from here on
        fi
    fi
    if [ "$HELPER_DONE" -eq 1 ] && [ ! -d /sys/module/nvidia_rs ] && [ -d /sys/module/nvidia_rs_dma_retention ]; then
        if ! root rmmod nvidia_rs_dma_retention; then
            rc=1
        else
            HELPER_DONE=0
        fi
    fi
    if [ -e "/sys/bus/pci/drivers/nvidia_rs/$BDF" ] || [ -d /sys/module/nvidia_rs ] || ! to_end helper_free; then
        rc=1
    fi
    return "$rc"
}
cleanup_nvidia_rs() {
    teardown_nvidia_rs || true
}
trap cleanup_nvidia_rs EXIT
if [ ! -d /sys/module/nvidia_rs_dma_retention ]; then
    root insmod kernel-open/nvidia_rs_dma_retention.ko
    HELPER_DONE=1
fi
# open_trace: the log shows each first open before it touches the GPU, and the removal.
root insmod kernel-open/nvidia_rs.ko "pci_target=$BDF" runtime_engines=1 open_trace=1
INSMOD_DONE=1
if [ ! -e "/sys/bus/pci/devices/$BDF/driver" ]; then
    put nvidia_rs "/sys/bus/pci/devices/$BDF/driver_override"
    OVERRIDE_DONE=1
    put "$BDF" /sys/bus/pci/drivers/nvidia_rs/bind
fi

set +e
HELLO_RC=0
# A signal during the load is no reason to start the workload, but the GPU still goes back below.
# Like to_end, but a signal ends the workload.
[ -n "$STOP" ] || (trap : INT TERM HUP; sudo timeout -k 5 30 python3 tools/rmapi_namespace_launcher.py \
    --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
    --bdf "0=$BDF" \
    --strace-out "$STRACE_OUT" \
    -- target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"; exit $?) || HELLO_RC=$?
echo "HELLO_RC=$HELLO_RC"
teardown_nvidia_rs
TEARDOWN_RC=$?
set -e
if [ "$TEARDOWN_RC" -ne 0 ]; then
    echo "ERROR: nvidia_rs teardown failed; $BDF may remain bound. Check the device and module state."
    echo "$MARK keeps gpu_binding.py from giving $BDF back to stock nvidia before a reboot."
    exit 2
fi
trap - EXIT

log_of_this_run() {
    log=$(sudo python3 tools/kernel_log.py --after "$LOG_START") || return 1
    printf '%s\n' "$log" | awk -v gpu="$BDF" '
        /nvidia_rs/ || index($0, gpu) || $0 == "kernel log records are missing here"' > "$DMESG_OUT"
}
to_end log_of_this_run

# A command that timed out is a stop signal (AGENTS.md), whatever the driver logged: no stock nvidia and no baseline after
# it. The teardown above was still right, because the workload was over and nvidia_rs could go on with DMA. These are
# TIMED_OUT of gpu_binding.py: 137 is "timeout -k" that had to kill.
case "$HELLO_RC" in
    124 | 137)
        echo "STOPPED: the workload timed out (HELLO_RC=$HELLO_RC). Leaving $BDF unbound, see $DMESG_OUT."
        echo "$MARK keeps gpu_binding.py from giving $BDF back to stock nvidia before a reboot. Stop all GPU work."
        exit 2 ;;
esac

echo "=== KEY DMESG LINES ($DMESG_OUT) ==="
to_end grep -E '474f000|rt |504d0070|4752001a|504d0071|504d0072|41430040|41430041' "$DMESG_OUT" || true

# Require the driver's own message and reject contradictory unload results. GR starts in the first open, so without one
# there is no such message. That counts only when the log shows it: there are the probe and then the end of the removal, up
# to which the trace was on, and there is no open or bring-up step. No record may be missing from before the load to that
# end, because the GPU can be opened before the driver logs its probe. A line that a program logged is no evidence:
# kernel_log.py writes "userspace: " before it.
if ! to_end awk -v gpu="$BDF" '
    BEGIN { own = "nvidia_rs " gpu ": "; prefix = own "bringup note 4752001a " }
    { sub(/^\[[ ]*[0-9]+\.[0-9]+\] /, "") }
    index($0, prefix) == 1 { seen = 1; if ($0 != prefix "00000000") failed = 1 }
    index($0, own "bringup note ") == 1 || $0 == "nvidia_rs: open-trace: glue-enter" { opened = 1 }
    $0 == "kernel log records are missing here" && !removed { missing = 1 }
    $0 == own "Rust PCI/DMA preparation complete; runtime engines armed for first open" { probed = 1 }
    probed && $0 == "nvidia_rs: open-trace: remove-exit" { removed = 1 }
    END { exit !(seen && !failed || removed && !opened && !missing) }' "$DMESG_OUT"; then
    echo "UNSAFE TO REBIND STOCK NVIDIA: clean GR unload (4752001a 00000000) of $BDF NOT observed, nor that nothing opened it!"
    echo "Leaving $BDF unbound. Do NOT open /dev/nvidia* on this GPU until root-caused."
    exit 2
fi

echo "=== REBIND STOCK NVIDIA & POST-RUN BASELINE ==="
still_healthy() {
    echo "tainted=$(cat /proc/sys/kernel/tainted)"
    if ! root python3 tools/gpu_binding.py health >/dev/null; then
        echo "WARNING: this host is not healthy after the $1. Stop all GPU work."
        exit 3
    fi
    echo "HEALTHY"
}
give_back
still_healthy restore  # the baseline opens the GPU again
timeout 20 target/hardware-hello/native-hello target/hardware-hello/native_hello.sm70.cubin "$BDF" "$SEED"
still_healthy baseline
exit "${STOP:-$HELLO_RC}"
