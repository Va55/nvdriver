#!/bin/busybox sh
if [ "$$" -ne 1 ]; then
    printf 'matched_guest_init.sh must run as PID 1 inside a disposable guest VM\n' >&2
    exit 1
fi
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
export LD_LIBRARY_PATH=/lab/cuda11:/lab/lib
bdf=
step() {
    label=$1; limit=$2; shift 2
    printf 'P4_STEP_BEGIN %s\n' "$label"
    read -r step_start _ < /proc/uptime
    rc=0
    # Kill the whole process group, including CUDA IPC and worker children.
    /bin/p4-timeout --signal=KILL "$limit" "$@" || rc=$?
    read -r step_end _ < /proc/uptime
    printf 'P4_STEP_ELAPSED %s seconds=%s\n' "$label" "$((${step_end%.*} - ${step_start%.*}))"
    printf 'P4_STEP_END %s rc=%s\n' "$label" "$rc"
    return "$rc"
}
load_stock() {
    step stock-insmod 20 insmod /lab/modules/nvidia.ko "$@"
    step stock-uvm-insmod 10 insmod /lab/modules/nvidia-uvm.ko
}

verify_rust_input() {
    digest=$(tr ' ' '\n' < /proc/cmdline | sed -n "s/^$1=//p")
    if [ "${#digest}" -ne 64 ] || [ -n "$(printf '%s' "$digest" | tr -d '0-9a-f')" ]; then
        printf 'Missing or invalid digest for %s\n' "$2" >&2
        return 1
    fi
    printf '%s  %s\n' "$digest" "$2" | sha256sum -c -
}

load_rust() {
    module=/tmp/nvidia_rs.ko
    helper=/tmp/nvidia_rs_dma_retention.ko
    firmware_dir=/lib/firmware/nvidia-rs/580.178.04
    mkdir -p "$firmware_dir"
    cp /lab/firmware/gp10x.fw "$firmware_dir/"
    cp /accept/guest/modules/nvidia_rs.ko "$module"
    cp /accept/guest/modules/nvidia_rs_dma_retention.ko "$helper"
    verify_rust_input p4_devinit_sha256 "$firmware_dir/gp10x.fw"
    if [ -f /etc/p4-gp104-linux-firmware.sha256 ]; then
        (cd /lib/firmware/nvidia/gp104 && sha256sum -c /etc/p4-gp104-linux-firmware.sha256)
    fi
    verify_rust_input p4_rust_sha256 "$module"
    verify_rust_input p4_rust_helper_sha256 "$helper"
    trace_option=$(tr ' ' '\n' < /proc/cmdline | sed -n 's/^p4_open_trace=//p')
    trace=unavailable
    case "$trace_option" in
        1) set -- "$@" open_trace=1; trace=Y ;;
        0) ;;
        *) return 1 ;;
    esac
    # nvidia_rs imports from it, and insmod resolves no dependencies.
    step rust-helper-insmod 10 insmod "$helper"
    step rust-insmod 25 insmod "$module" "$@" \
        runtime_engines=1 bringup=0 driver_version=580.178.04
    params=/sys/module/nvidia_rs/parameters
    runtime=$(cat "$params/runtime_engines")
    bringup=$(cat "$params/bringup")
    if [ "$trace" = Y ]; then
        trace=$(cat "$params/open_trace") || return 1
        [ "$trace" = Y ] || return 1
    fi
    version=$(cat "$params/driver_version")
    printf 'P4_RUST_PARAMS runtime_engines=%s bringup=%s open_trace=%s driver_version=%s\n' \
        "$runtime" "$bringup" "$trace" "$version"
    [ "$runtime" = Y ] && [ "$bringup" = 0 ] &&
        [ "$version" = 580.178.04 ]
}

cleanup() {
    proc_modules=${P4_PROC_MODULES:-/proc/modules}
    proc_mounts=${P4_PROC_MOUNTS:-/proc/mounts}
    sys_pci=${P4_SYS_PCI:-/sys/bus/pci}
    if [ "$$" -ne 1 ]; then
        case "$proc_modules:$proc_mounts:$sys_pci" in
            /proc/*|*:/proc/*|/sys/*|*:/sys/*)
                printf 'Refusing to run guest cleanup against host paths outside PID 1\n' >&2
                return 1
                ;;
        esac
    fi
    status=0
    if grep -q '^nvidia_rs ' "$proc_modules" 2>/dev/null; then
        if [ ! -r "$proc_mounts" ]; then status=1; else
            for node in /sys/module /proc/driver /dev/nvidia-uvm /dev/nvidia0 /dev/nvidiactl; do
                mnt_rc=0; grep -q " $node " "$proc_mounts" || mnt_rc=$?
                if [ "$mnt_rc" -eq 0 ]; then step "umount-${node##*/}" 10 umount "$node" || status=1; elif [ "$mnt_rc" -ne 1 ]; then status=1; fi
            done
        fi
        if [ -n "$bdf" ] && [ -e "$sys_pci/drivers/nvidia_rs/$bdf" ]; then
            step rust-unbind 12 sh -c 'printf "%s\n" "$1" > "$2/drivers/nvidia_rs/unbind"' sh "$bdf" "$sys_pci" || status=1
        fi
        step rust-rmmod 12 rmmod nvidia_rs || status=1
    fi
    # It stays when it holds a PCI claim: DMA of the GPU was not confirmed stopped.
    if grep -q '^nvidia_rs_dma_retention ' "$proc_modules" 2>/dev/null; then step rust-helper-rmmod 10 rmmod nvidia_rs_dma_retention || status=1; fi
    if grep -q '^nvidia_uvm ' "$proc_modules" 2>/dev/null; then step stock-uvm-rmmod 10 rmmod nvidia_uvm || status=1; fi
    if grep -q '^nvidia ' "$proc_modules" 2>/dev/null; then step stock-rmmod 12 rmmod nvidia || status=1; fi
    if grep -q '^drm ' "$proc_modules" 2>/dev/null; then step drm-rmmod 10 rmmod drm || status=1; fi
    mod_rc=0; grep -Eq '^(nvidia_uvm|nvidia|nvidia_rs|nvidia_rs_dma_retention) ' "$proc_modules" 2>/dev/null || mod_rc=$?
    if [ "$mod_rc" -ne 1 ] || { [ -n "$bdf" ] && [ -e "$sys_pci/devices/$bdf/driver" ]; }; then status=1; fi
    # PCI unbind can succeed even when the driver's void remove callback reports an error.
    if dmesg_log=$(dmesg); then
        log_rc=0; printf '%s\n' "$dmesg_log" | grep -Eiq 'Devinit DMA (retained|drain failed)|unload:.*(failed|retained|all-ones)|runtime worker teardown (failed|reported error)|retaining GP104 DMA mappings after an unverified stop|BUG:|Oops:|Kernel panic' || log_rc=$?
        [ "$log_rc" -eq 1 ] || status=1
    else status=1; fi
    printf 'P4_TEARDOWN_EXIT=%s\n' "$status"
    return "$status"
}

main() {
    set -e
    for m in netfs fscache 9pnet 9pnet_virtio 9p; do insmod "/$m.ko"; done
    mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 lab /lab
    mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 accept /accept
    mkdir -p /dev/shm
    mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /dev/shm
    grep -q ' /dev/shm tmpfs rw,' /proc/mounts
    step shm-reexec 10 /bin/p4-shm-probe
    test "$(uname -r)" = 5.15.0-204-generic
    step drm-insmod 10 insmod /lab/modules/drm.ko
    for p in /sys/bus/pci/devices/*; do
        [ -r "$p/vendor" ] && [ -r "$p/device" ] || continue
        if [ "$(cat "$p/vendor")" = 0x10de ] && [ "$(cat "$p/device")" = 0x1bb3 ]; then
            test -z "$bdf"
            bdf=${p##*/}
        fi
    done
    mode=$(tr ' ' '\n' < /proc/cmdline | sed -n 's/^p4_mode=//p')
    printf 'P4_MODE=%s KERNEL=%s BDF=%s\n' "$mode" "$(uname -r)" "$bdf"
    echo P4_WORKLOAD_SET=cuda
    case "$mode" in
        preflight-stock|preflight-rust)
            test -z "$bdf"
            case "$mode" in
                preflight-stock)
                    # The stock module reaches module_init and returns ENODEV
                    # on a guest with no GPU. UVM cannot load without nvidia.
                    attempt=0
                    step stock-no-device-insmod 90 insmod /lab/modules/nvidia.ko NVreg_RegisterPCIDriver=0 || attempt=$?
                    test "$attempt" -eq 19
                    dmesg | grep -Fq 'NVRM: No NVIDIA GPU found.'
                    echo P4_STOCK_EXPECTED_ENODEV
                    ;;
                preflight-rust) load_rust pci_target= ;;
            esac
            for payload in /lab/bin/nvidia-smi /lab/bin/native-hello /accept/bin/p4_smoke /accept/bin/cuda_parity_suite /accept/bin/cuda_llm_engine_parity; do
                step loaders 30 /lib64/ld-linux-x86-64.so.2 --list "$payload"
            done
            for library in /lab/lib/libcuda.so.1 /lab/lib/libnvidia-ptxjitcompiler.so.1 \
                /lab/cuda11/libcublas.so.11 /lab/cuda11/libcublasLt.so.11 /lab/cuda11/libcufft.so.10 \
                /lab/cuda11/libcurand.so.10 /lab/cuda11/libnvrtc.so.11.2 /lab/cuda11/libnvrtc-builtins.so.11.8 \
                /lab/cuda11/libcusparse.so.11 /lab/cuda11/libcusolver.so.11; do
                step loaders 30 /lib64/ld-linux-x86-64.so.2 --list "$library"
            done
            echo P4_PREFLIGHT_PASS
            return
            ;;
        stock|rust) test -n "$bdf" ;;
        *) return 2 ;;
    esac
    if [ "$mode" = stock ]; then
        load_stock
        cat /proc/driver/nvidia/version
        for item in nvidiactl:195:255 nvidia0:195:0; do
            name=${item%%:*}; nums=${item#*:}
            [ -e "/dev/$name" ] || mknod "/dev/$name" c "${nums%:*}" "${nums#*:}"
        done
        major=$(awk '$2=="nvidia-uvm"{print $1}' /proc/devices)
        [ -e /dev/nvidia-uvm ] || mknod /dev/nvidia-uvm c "$major" 0
        driver=nvidia
    else
        load_rust pci_target="$bdf"
        mkdir -p /dev/char
        for pair in nvidiactl:nvidia-rs-rmapi-ctl nvidia0:nvidia-rs-rmapi-gpu0 nvidia-uvm:nvidia-rs-uvm; do
            node=${pair%:*}; replacement=${pair#*:}
            test -c "/dev/$replacement"
            touch "/dev/$node"
            mount --bind "/dev/$replacement" "/dev/$node"
        done
        ln -sf ../nvidiactl /dev/char/195:255
        ln -sf ../nvidia0 /dev/char/195:0
        mkdir -p "/tmp/proc_driver/nvidia/gpus/$bdf" /tmp/sys_module/nvidia /tmp/sys_module/nvidia_uvm
        printf 'ModifyDeviceFiles: 0\nDeviceFileUID: 0\nDeviceFileGID: 0\nDeviceFileMode: 438\n' > /tmp/proc_driver/nvidia/params
        printf 'NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.178.04\n' > /tmp/proc_driver/nvidia/version
        printf 'live\n' > /tmp/sys_module/nvidia/initstate
        printf 'live\n' > /tmp/sys_module/nvidia_uvm/initstate
        mount --bind /tmp/proc_driver /proc/driver
        mount --bind /tmp/sys_module /sys/module
        driver=nvidia_rs
    fi
    test "$(basename "$(readlink "/sys/bus/pci/devices/$bdf/driver")")" = "$driver"
    step nvidia-smi 15 /lab/bin/nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader
    for irq in "/sys/bus/pci/devices/$bdf"/msi_irqs/*; do
        [ -r "$irq" ] || continue
        printf 'P4_IRQ vector=%s mode=%s\n' "${irq##*/}" "$(cat "$irq")"
    done
    for seed in 317735713 3630928240; do
        step "native-hello-$seed" 30 /lab/bin/native-hello /accept/bin/native_hello.sm61.cubin "$bdf" "$seed"
    done
    step cuda-smoke 30 /accept/bin/p4_smoke
    # Allow time for library exit and driver file release as well as compute execution.
    step cuda-parity 90 /accept/bin/cuda_parity_suite /accept/bin/native_hello.sm61.cubin "$bdf"
    step cuda-llm 60 /accept/bin/cuda_llm_engine_parity
    echo P4_CUDA_PASS
}
# Run set -e in a subshell, and always perform bounded teardown in PID 1.
(main)
result=$?
# Rediscover the device for the teardown assertion. The cold modes have none.
for p in /sys/bus/pci/devices/*; do
    [ -r "$p/vendor" ] && [ -r "$p/device" ] || continue
    if [ "$(cat "$p/vendor")" = 0x10de ] && [ "$(cat "$p/device")" = 0x1bb3 ]; then bdf=${p##*/}; fi
done
cleanup || { [ "$result" -ne 0 ] || result=1; }
dmesg | grep -Ei 'nvidia_rs|NVRM|BUG:|Oops:|Xid|DMAR' | tail -80
echo "P4_GUEST_EXIT=$result"
if [ "$$" -eq 1 ]; then
    poweroff -f
fi
