#!/bin/bash
# The handoff's full validation list. Prints one PASS/FAIL/SKIP line per step, in the order listed below; logs go
# to target/validate-logs/. A strict ledger failure stops before compilation.
# Exit status is nonzero if any step failed.
# Steps run side by side, limited by CPU count and free memory; --jobs 1 (or NV_RS_VALIDATE_JOBS=1) runs them one by one.
# NV_RS_VALIDATE_GIB=N replaces the measured free memory, for a container whose limit is below the host's.
# Pass --offline (or NV_RS_SKIP_LIVE=1) to skip the host-kernel `run_live_control.py` step.
# The documented call is `sh tools/validate_all.sh`: continue in bash, which the steps below need.
if [ -z "${BASH_VERSION:-}" ]; then
    for shell in /bin/bash /usr/bin/bash "$(command -v bash)"; do
        [ ! -x "$shell" ] || exec "$shell" "$0" "$@"
    done
    echo "error: bash is required" >&2
    exit 2
fi
set +o posix
cd "$(dirname "$0")/.." || exit 2
export PATH="$HOME/.cargo/bin:$PATH"
SKIP_LIVE=${NV_RS_SKIP_LIVE:-0}
JOBS=${NV_RS_VALIDATE_JOBS:-$(nproc 2>/dev/null || echo 1)}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --offline) SKIP_LIVE=1 ;;
        --jobs) JOBS=${2:-}; [ "$#" -lt 2 ] || shift ;;
        --jobs=*) JOBS=${1#--jobs=} ;;
        -h|--help)
            echo "usage: $0 [--offline] [--jobs N]"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
    shift
done
[[ $JOBS =~ ^[1-9][0-9]{0,3}$ ]] || { echo "invalid number of jobs: '$JOBS' (expected 1 to 9999)" >&2; exit 2; }
[[ ${NV_RS_VALIDATE_GIB:-1} =~ ^[1-9][0-9]{0,3}$ ]] || { echo "invalid NV_RS_VALIDATE_GIB=$NV_RS_VALIDATE_GIB (expected 1 to 9999)" >&2; exit 2; }
case "$SKIP_LIVE" in
    0|1) ;;
    *) echo "invalid NV_RS_SKIP_LIVE=$SKIP_LIVE (expected 0 or 1)" >&2; exit 2 ;;
esac
LOGS=target/validate-logs; mkdir -p "$LOGS"; rc=0
run_step() {
    local name=$1
    shift
    if "$@" >"$LOGS/$name.log" 2>&1; then
        echo "PASS $name"
    else
        local status=$?
        echo "FAIL $name (see $LOGS/$name.log)"
        rc=1
        return "$status"
    fi
}
run_skip77_step() {
    local n=$1 c
    shift
    "$@" >"$LOGS/$n.log" 2>&1
    c=$?
    case $c in
        0) echo "PASS $n" ;;
        77) echo "SKIP $n (see $LOGS/$n.log)" ;;
        *) echo "FAIL $n (see $LOGS/$n.log)"; rc=1; return 1 ;;
    esac
    return 0
}
# A heuristic check: PASS on successful exit with CLEAN in the last line, WARN otherwise. Never fails the run.
run_warn_step() {
    local n=$1 clean=$2 last status
    shift 2
    # the log of an earlier run must not stand in for this one's; `true`, because a failed redirection of `:` ends dash
    if ! true 2>/dev/null >"$LOGS/$n.log"; then
        echo "WARN $n: cannot write $LOGS/$n.log"
        return 0
    fi
    "$@" >"$LOGS/$n.log" 2>&1
    status=$?
    last=$(tail -n 1 "$LOGS/$n.log")
    if [ "$status" -ne 0 ]; then
        echo "WARN $n: exited with status $status (see $LOGS/$n.log)"
        return 0
    fi
    case $last in
        *"$clean"*) echo "PASS $n: $last" ;;
        *) echo "WARN $n: ${last:-no output} (see $LOGS/$n.log)" ;;
    esac
}
run_optional_step() {
    local n=$1
    shift
    if "$@" >"$LOGS/$n.log" 2>&1; then
        echo "PASS $n"
    elif [ "$?" -eq 2 ]; then
        echo "SKIP $n (see $LOGS/$n.log)"
    else
        echo "FAIL $n (see $LOGS/$n.log)"
        rc=1
        return 1
    fi
}
# Work that several steps share. In a one-by-one run the first of those steps does it; it has no line unless it fails.
run_prepare() {
    [ "$JOBS" -gt 1 ] || return 0
    "${@:2}" >"$LOGS/$1.log" 2>&1 && return 0
    echo "FAIL $1 (see $LOGS/$1.log)"
    return 1
}
skip_step() {
    local name=$1 reason=$2
    echo "$reason" >"$LOGS/$name.log"
    echo "SKIP $name ($reason)"
}

# The scheduler. `step`, `skip77_step`, `warn_step`, `optional_step` and `prepare` only list a step; run_steps runs them.
# Variables set in front of a listed step (all optional):
#   needs="A B"  start after A and B ended, whatever their result: this step uses files they write, or they use its files
#   gate=A       like needs, and skip this step if A failed or was skipped
#   lock=NAME    never run together with another step that has the same lock
#   cpus=N       CPUs it keeps busy on average (default 1); 0 for one that mostly waits
#   gib=N        its peak memory in GiB (default 0)
#   secs=N       roughly how long it takes; only decides which step starts first
# Each run leaves the start and end of its steps, in seconds, in $LOGS/times.txt: `sort -n` shows what to improve next.
# A step may only refer to steps listed before it, so there are no cycles.
unset needs gate lock cpus gib secs # not from the caller's environment
NAME=() KIND=() CMD=() DEPS=() GATE=() LOCK=() CPUS=() GIB=() SECS=()
declare -A INDEX=() PID_STEP=() PID_START=()
list_step() {
    local kind=$1 name=$2 dep i=${#NAME[@]}
    shift 2
    [ -z "${INDEX[$name]:-}" ] || { echo "error: step $name is listed twice" >&2; exit 2; }
    DEPS[i]=
    for dep in ${needs:-} ${gate:-}; do
        [ -n "${INDEX[$dep]:-}" ] || { echo "error: step $name needs $dep, which is not listed before it" >&2; exit 2; }
        DEPS[i]+=" ${INDEX[$dep]}"
    done
    INDEX[$name]=$i NAME[i]=$name KIND[i]=$kind GATE[i]=${gate:+${INDEX[$gate]}} LOCK[i]=${lock:-}
    CPUS[i]=${cpus:-1} GIB[i]=${gib:-0} SECS[i]=${secs:-1}
    printf -v "CMD[i]" '%q ' "$@"
}
for kind in step skip77_step warn_step optional_step prepare; do eval "$kind() { list_step $kind \"\$@\"; }"; done

# Sets STARTED to the time process $1 started, in clock ticks since boot, or to nothing if there is no such process.
start_time() {
    STARTED=
    read -r STARTED 2>/dev/null <"/proc/$1/stat" || return 1
    set -- ${STARTED##*) }
    STARTED=${20}
}

# Is process group $1 still the one whose first process started at PID_START[$1]? The number stays taken as long as the
# group has a process, so a first process with another start time means that the group is gone and its number was reused.
same_group() {
    start_time "$1" || return 0 # only later processes of the group are left, or nothing
    [ "$STARTED" = "${PID_START[$1]:-}" ]
}

# Stop these process groups (each step has its own, numbered like its first process): SIGINT first, as Ctrl-C in a
# terminal does, because the Python tests remove their temporary files on it; SIGTERM after 5 s; SIGKILL after 40 s.
stop_steps() {
    local pid sig=INT n=0 left=("$@")
    while [ "${#left[@]}" -gt 0 ]; do
        case $n in 0) sig=INT ;; 50) sig=TERM ;; 400) sig=KILL ;; 410) break ;; *) sig=0 ;; esac
        for pid in "${!left[@]}"; do
            # a group that is gone is never signalled again: its number may be reused
            { same_group "${left[pid]}" && kill "-$sig" -- "-${left[pid]}" 2>/dev/null; } || unset "left[pid]"
        done
        sleep 0.1
        n=$((n + 1))
    done
}

STATUS=() # exit status of each step that ended; "skipped" when its gate did not pass
run_steps() {
    local n=${#NAME[@]} i dep best pid candidate status shown=0 cpus_free=$JOBS gib_free=0 key value
    local -a rank=() state=() why=() began=() STEP_PID=()
    local t0=${EPOCHREALTIME/[.,]/}
    local -A held=()
    while read -r key value _; do [ "$key" != MemAvailable: ] || gib_free=$((value / 1048576 - 1)); done 2>/dev/null </proc/meminfo
    gib_free=${NV_RS_VALIDATE_GIB:-$gib_free}
    # rank: seconds until the end of the longest chain that starts with this step
    for ((i = n - 1; i >= 0; i--)); do
        rank[i]=$((${rank[i]:-0} + SECS[i]))
        for dep in ${DEPS[i]}; do ((rank[dep] >= rank[i])) || rank[dep]=${rank[i]}; done
        ((CPUS[i] <= JOBS && JOBS > 1)) || CPUS[i]=$JOBS # with one job every step takes the only CPU, also a cpus=0 one
    done
    exec 3>"$LOGS/times.txt" || exit 2
    mkfifo "$RUN_DIR/pipe" && exec 4<>"$RUN_DIR/pipe" || exit 2
    while :; do
        # asked to stop, the script itself was killed, or its directory was deleted, where a request could not arrive
        if [ -e "$RUN_DIR/stop" ] || [ ! -p "$RUN_DIR/pipe" ] || ! kill -0 "$$" 2>/dev/null; then
            stop_steps "${!PID_STEP[@]}"
            rm -rf "$RUN_DIR"
            exit 1
        fi
        # lines come out in list order, each as soon as everything before it has ended
        while ((shown < n)) && [ "${state[shown]:-}" = ended ]; do cat "$RUN_DIR/$shown"; shown=$((shown + 1)); done
        best=
        for ((i = shown; i < n; i++)); do
            [ -z "${state[i]:-}" ] && [ -z "${held[${LOCK[i]:-none}]:-}" ] || continue
            for dep in ${DEPS[i]}; do [ "${state[dep]:-}" = ended ] || continue 2; done
            # a step that does not fit in memory lets others pass; one that is alone always runs
            ((GIB[i] <= gib_free || ${#PID_STEP[@]} == 0)) || continue
            if [ -z "$best" ] || { ((JOBS > 1)) && ((rank[i] > rank[best])); }; then best=$i; fi
        done
        if [ -n "$best" ] && ((CPUS[best] <= cpus_free)); then
            i=$best
            if [ -n "${GATE[i]}" ] && [ "${STATUS[GATE[i]]}" != 0 ]; then
                why[i]=${why[GATE[i]]:-${NAME[GATE[i]]/_/ }}
                skip_step "${NAME[i]}" "${why[i]% build} build failed" >"$RUN_DIR/$i"
                STATUS[i]=skipped state[i]=ended
                continue
            fi
            # set -m: each step gets a process group of its own, and SIGINT keeps its default action in the tests
            set -m
            (
                exec 5>&4 3>&- 4>&-
                # Registered before it does any work, so that `supervise` can stop it if the scheduler is killed. If the
                # list is still open after the write, `supervise` will read a complete record; if not, do not start.
                start_time "$BASHPID" && echo "$STARTED" >"$RUN_DIR/groups/$BASHPID" && [ -d "$RUN_DIR/groups" ] || exit 1
                eval "run_${KIND[i]} ${NAME[i]} ${CMD[i]}" 5>&-
                printf '%s\n' "$?" >"$RUN_DIR/$i.status" || exit 1
                printf '\n' >&5
            ) >"$RUN_DIR/$i" </dev/null &
            PID_STEP[$!]=$i STEP_PID[i]=$!
            start_time "$!"
            PID_START[$!]=$STARTED
            set +m
            state[i]=running began[i]=$(((${EPOCHREALTIME/[.,]/} - t0) / 100000))
            cpus_free=$((cpus_free - CPUS[i])) gib_free=$((gib_free - GIB[i]))
            [ -z "${LOCK[i]}" ] || held[${LOCK[i]}]=1
            continue
        fi
        ((${#PID_STEP[@]})) || break
        # The pipe only wakes the scheduler. A timed read can consume a notification without reporting it.
        read -r -t 1 <&4 || :
        # Look for dead workers before reading statuses so a worker that just finished has a chance to report.
        i= dep=" $(jobs -rp | tr '\n' ' ')"
        for pid in "${!PID_STEP[@]}"; do
            candidate=${PID_STEP[$pid]}
            if ! read -r status 2>/dev/null <"$RUN_DIR/$candidate.status"; then
                [[ $dep != *" $pid "* ]] || continue
                wait "$pid"
                status=$?
                [ "$status" -ne 0 ] || status=1
                stop_steps "$pid" # what it started may still run, and its lock is released below
            fi
            i=$candidate
            break
        done
        [ -n "$i" ] || continue
        unset "PID_STEP[${STEP_PID[i]}]"
        echo ended >"$RUN_DIR/groups/${STEP_PID[i]}"
        STATUS[i]=$status state[i]=ended value=$(((${EPOCHREALTIME/[.,]/} - t0) / 100000))
        printf '%d.%d %d.%d %s\n' $((began[i] / 10)) $((began[i] % 10)) $((value / 10)) $((value % 10)) "${NAME[i]}" >&3
        cpus_free=$((cpus_free + CPUS[i])) gib_free=$((gib_free + GIB[i]))
        [ -z "${LOCK[i]}" ] || unset "held[${LOCK[i]}]"
        [ "$status" -eq 0 ] || rc=1
        # a step that was killed before it could report is a failure with a line of its own
        [ "$status" -eq 0 ] || [ -s "$RUN_DIR/$i" ] || echo "FAIL ${NAME[i]} (ended with status $status, see $LOGS/${NAME[i]}.log)" >"$RUN_DIR/$i"
    done
    ((shown == n)) || { echo "error: only $shown of $n steps ran" >&2; exit 2; }
    echo "$rc ${STATUS[INDEX[test]]}" >"$RUN_DIR/result"
}

# Runs run_steps in a child and only waits for it. While bash is busy starting processes it can lose a signal, trap or
# not (seen with 5.3, about one in twenty), so the scheduler takes no signals: it looks for the file `stop` instead.
supervise() {
    local stop= pid file
    RUN_DIR=$(mktemp -d "$LOGS/.run.XXXXXX") && mkfifo "$RUN_DIR/idle" && mkdir "$RUN_DIR/groups" && exec 6<>"$RUN_DIR/idle" || exit 2
    set -m
    run_steps 6>&- &
    pid=$!
    set +m
    trap 'stop=129; : >"$RUN_DIR/stop"' HUP; trap 'stop=130; : >"$RUN_DIR/stop"' INT; trap 'stop=143; : >"$RUN_DIR/stop"' TERM
    while kill -0 "$pid" 2>/dev/null; do read -r -t 0.2 <&6; done
    # If the scheduler was killed, stop what it left running. The rename closes the list: no step can start after it.
    mv "$RUN_DIR/groups" "$RUN_DIR/left" 2>/dev/null
    for file in "$RUN_DIR"/left/*; do
        [ -s "$file" ] || continue # none left, or a step that was still registering: it will find the list closed
        pid=${file##*/}
        read -r PID_START[$pid] <"$file"
        [ "${PID_START[$pid]}" = ended ] || PID_STEP[$pid]=0
    done
    [ "${#PID_STEP[@]}" -eq 0 ] || stop_steps "${!PID_STEP[@]}"
    trap - INT TERM HUP
    exec 6>&-
    [ -z "$stop" ] || { rm -rf "$RUN_DIR"; exit "$stop"; }
    read -r rc test_status <"$RUN_DIR/result" || { echo "error: the steps did not finish" >&2; rc=2; }
    rm -rf "$RUN_DIR"
    [ "$rc" != 2 ] || exit 2
}
STOCK_KMODS_DIR=${NV_RS_STOCK_KMODS_DIR:-target/stock-580-kmods}
ORACLE_PYTHON=${REA_PYTHON:-python3}
if [ "$ORACLE_PYTHON" = "python3" ] && [ -x "$HOME/.local/opt/rea-python/bin/python" ]; then
    ORACLE_PYTHON="$HOME/.local/opt/rea-python/bin/python"
fi
if [ -f "$STOCK_KMODS_DIR/nvidia/nv-kernel.o_binary" ]; then
    run_step parity_ledger_strict python3 tools/build_parity_ledger.py --strict --check || exit "$rc"
else
    echo "SKIP parity_ledger_strict (stock 580.178.04 binaries not present in $STOCK_KMODS_DIR)"
fi
# Shared by the steps that build the driver object (modules, audit, test_gpu_arch_codegen) and by the host fixtures.
gib=2 secs=40 prepare kernel_rlibs make -C src/nvidia rlibs
gib=2 secs=40 prepare host_rlibs python3 tools/ensure_host_rlibs.py
step fmt cargo fmt --all -- --check
# cargo locks its target directory, so steps that share one take turns. clippy and the generation checks can use nothing
# that `cargo test` builds: directories of their own let them run next to it.
gib=4 secs=50 step clippy env CARGO_TARGET_DIR=target/validate-clippy cargo clippy --workspace --all-targets -- -D warnings
lock=cargo cpus=2 gib=6 secs=80 step test cargo test --workspace
step validate_all_summary python3 tests/offline/test_validate_all_summary.py
secs=6 step validate_all_parallel python3 tests/offline/test_validate_all_parallel.py
# Stock oracles: exit 2 (SKIP) when Unicorn, pyelftools or the 580.178.04 object
# is unavailable, as tools/gp106/check.sh does; an oracle mismatch still fails (exit 1).
stock_oracle_preflight() {
    if ! "$ORACLE_PYTHON" -c 'import unicorn, elftools' >/dev/null 2>&1; then
        echo "SKIP: $ORACLE_PYTHON cannot import Unicorn and pyelftools (set REA_PYTHON to run)"
        return 2
    fi
    if ! "$ORACLE_PYTHON" -c 'import sys; sys.path.insert(0, "tools"); from _binary_path import resolve_580_binary; sys.exit(0 if resolve_580_binary().is_file() else 1)' >/dev/null 2>&1; then
        echo "SKIP: reference 580.178.04 object not found (set NV_RS_580_BINARY to run)"
        return 2
    fi
}
clock_gating_oracle() {
    stock_oracle_preflight || return 2
    "$ORACLE_PYTHON" tools/check_gpu_clock_gating_binary.py --chip-hal "$1" --check || return 1
}
gp106_acr_oracle() {
    stock_oracle_preflight || return 2
    "$ORACLE_PYTHON" tools/check_gpu_gp106_acr_binary.py || return 1
}
optional_step gpu_clock_gating_gv100 clock_gating_oracle 0x23
optional_step gpu_clock_gating_gm200 clock_gating_oracle 0x1a
optional_step gpu_gp106_acr_binary gp106_acr_oracle
step dev_health_module_state python3 tests/offline/test_dev_health_module_state.py
step generation_contributor_map python3 -B tools/generate_generation_guide.py --check
step test_generation_contributor_map python3 -B tests/offline/test_generation_contributor_map.py
lock=generation secs=17 step generation_integration env CARGO_TARGET_DIR="$PWD/target/validate-generation" NV_RS_VERIFY_GENERATION=1 python3 tests/offline/test_generation_integration.py
lock=generation secs=5 step generation_readiness env CARGO_TARGET_DIR="$PWD/target/validate-generation" python3 tools/verify_generation_readiness.py
step test_uninstall_unbind_order python3 tests/offline/test_uninstall_unbind_order.py
step board_reference python3 tests/offline/test_board_reference.py
step hda_audio_probe python3 tests/offline/test_hda_audio_probe.py
secs=6 step gsp_firmware_store python3 tests/offline/test_gsp_firmware_store.py
step startup_provenance python3 tests/offline/test_startup_provenance.py
step test_bind_dev_nodes python3 tests/offline/test_dev_loop_and_fw_extractor.py TestBindDevNodesArguments
step ga10x_firmware_request python3 tools/test_ga10x_firmware_request.py src/nvidia/kernel/ga10x_gsp.rs src/nvidia/src/gpu/gsp_image.rs
step ga10x_parity_cleanup python3 tests/vm/test_ga10x_core_parity_cleanup.py
step gsp_radix3_adapter python3 tests/offline/test_gsp_radix3_adapter.py
step sleep_buffer_adapter python3 tests/offline/test_sleep_buffer.py
step nano_timer_adapter python3 tests/offline/test_nano_timer_adapter.py
step sriov_reveal_adapter python3 tests/offline/test_sriov_reveal.py
step rmapi_hold_out python3 tests/offline/test_rmapi_hold_out.py
step thread_state_adapter python3 tests/offline/test_thread_state_adapter.py
step ga10x_cmdq_push python3 tools/test_ga10x_cmdq_push.py src/nvidia/kernel/ga10x_gsp.rs src/nvidia/src/gpu/ga10x_gsp.rs
secs=15 step test_dev_reload python3 tests/offline/test_dev_loop_and_fw_extractor.py TestDevLoopScripts
cpus=0 secs=100 skip77_step ac_unplug_helpers bash tests/vm/test_ac_unplug_log_helpers.sh # exit 77 = parts skipped (no user systemd 254, noexec tmp); a syntax error (2) is a FAIL
step gpu_load_gate python3 tests/vm/test_gpu_load_gate.py
step test_selected_device_aliases python3 tests/offline/test_dev_loop_and_fw_extractor.py TestSelectedDeviceAliases
secs=7 step test_ioctl_capture python3 tests/offline/test_ioctl_capture.py
needs=kernel_rlibs secs=7 step test_capture_verdict_tools python3 tests/offline/test_capture_hello_and_verdict_tools.py
step desktop_output_route python3 tests/vm/test_desktop_output_route.py
step connector_edid python3 tests/vm/test_connector_edid.py
step drm_imported_framebuffer python3 tests/vm/test_drm_imported_framebuffer.py
step drm_prime_after_removal python3 tests/vm/test_drm_prime_after_removal.py
step nvkms_boot_displays python3 tests/vm/test_nvkms_boot_displays.py
step gl_vk_probe_args python3 tests/vm/test_gl_vk_probe_args.py
step gl_vk_probe_egl_device python3 tests/vm/test_gl_vk_probe_egl_device.py
step desktop_smoke_args python3 tests/vm/test_desktop_smoke_args.py
step desktop_crc python3 tests/vm/test_desktop_crc.py
step desktop_gl_probe_gate python3 tests/offline/test_verify_desktop_gl_probe.py
step desktop_acceptance_script python3 tests/offline/test_verify_desktop_acceptance.py
for t in device_software entry_gate software_manager timeout_runtime pf_software dma_bridge clock_store file_cleanup gpu_arch_codegen gpu_registry pci_bridge registry_bridge rom_capture_bridge system_memory_bridge thread_state_bridge wpr_shadow_owner; do
    case $t in
        gpu_arch_codegen) needs=kernel_rlibs gib=2 secs=20 step test_$t sh tools/test_$t.sh ;;
        *) needs=host_rlibs secs=4 step test_$t sh tools/test_$t.sh ;;
    esac
done
needs=host_rlibs optional_step test_native_compute sh tools/test_native_compute.sh
needs=host_rlibs cpus=2 gib=2 secs=60 step test_kernel_unit sh tools/test_kernel_unit.sh
secs=5 step test_kernel_make_flags python3 tests/offline/test_kernel_make_flags.py
step test_kernel_module_gate python3 tests/kernel-module-gate/test_gate_cases.py
step test_symbol_conformance python3 tests/kernel-module-gate/test_symbol_conformance.py
step test_replay_uvm_status python3 tests/offline/test_replay_uvm_status.py
step test_kernel_archive python3 tests/kernel-module-gate/test_kernel_archive.py
skip77_step test_rust_kbuild python3 tests/kernel-module-gate/test_rust_kbuild.py
step test_first_open_verdict python3 tests/first-open-verdict/test_runner.py
step test_parity_ledger python3 tests/parity-ledger/test_ledger_integrity.py
step composable_qualification python3 tests/offline/test_qualify_composable_hardware.py
step qualification_assembly python3 tests/offline/test_assemble_qualification_evidence.py
step build_receipt python3 tests/offline/test_build_receipt.py
step qualification_cargo python3 tests/offline/test_qualification_cargo.py
step evidence_json python3 tests/offline/test_evidence_json.py
for t in gpu_firmware_owner lsf_image_owner; do needs=host_rlibs secs=3 step test_$t bash tools/test_$t.sh; done
step ctrl_ext_commands python3 tools/check_ctrl_ext_commands.py
step check_silent_errors python3 tests/silent-errors/test_check_silent_errors.py
secs=8 warn_step silent_errors "; 0 fatal" python3 tools/check_silent_errors.py --warn-only
step test_nvkms_idle_base_channel python3 tests/vm/test_nvkms_idle_base_channel.py
step test_drm_bar1_wc python3 tests/modeset/test_drm_bar1_wc.py
step test_bar1_saved_state python3 tests/offline/test_bar1_saved_state.py
needs=kernel_rlibs cpus=2 gib=2 secs=70 step modules make modules
needs=kernel_rlibs gib=2 secs=40 step audit make -C src/nvidia audit-codegen
needs=audit step native_codegen python3 tools/check_native_codegen.py
optional_step gsp_620_headers python3 tools/oracle_gsp_620.py
lock=cargo optional_step gp106_oracles bash tools/gp106/check.sh all
gib=2 secs=42 step guest_build sh tools/vm/build_guest_test.sh
gate=guest_build step initramfs sh tools/vm/build_initramfs.sh
gate=initramfs gib=1 secs=9 step guest python3 tools/vm/run_guest.py
gate=initramfs gib=1 secs=9 step guest_iommu python3 tools/vm/run_guest.py --iommu
needs="guest guest_iommu" step result_gate python3 tests/vm/test_result_gate.py
needs="guest guest_iommu" step run_guest_report python3 tests/vm/test_run_guest_report.py
step git_isolation python3 tests/offline/test_git_isolation.py
step guest_poweroff_marker python3 tests/offline/test_guest_poweroff_marker.py
supervise
# A fresh tree needs the compat32 probe before the live control test can run.
# Never load the module after an earlier validation step failed: the repeated
# checks in this invocation are authoritative even when a prior offline run
# passed.
if [ "$rc" -ne 0 ]; then
    skip_step live "an earlier validation step failed"
elif [ "$SKIP_LIVE" = "1" ]; then
    skip_step live "--offline / NV_RS_SKIP_LIVE=1"
elif [ ! -x target/compat32-rust-driver ] && ! run_step compat32_build python3 tools/build_compat32_probe.py \
        --node /dev/nvidia-rsctl --out target/compat32-rust-driver; then
    skip_step live "compat32 probe build failed"
else
    run_step live sudo -n python3 tools/run_live_control.py
fi
echo "cargo test exit status: $test_status (see $LOGS/test.log)"
awk -v status="$test_status" '
    /^test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed;/ {p+=$4; f+=$6; n++}
    END {
        if (n) print "observed tests passed",p+0,"failed",f+0,"(completed suites only)"
        else print "test counts unavailable (no completed suite summaries)"
        if (status != 0) print "test results partial; cargo test failed"
    }
' "$LOGS/test.log"
MODINFO=$(command -v modinfo 2>/dev/null || ([ -x /sbin/modinfo ] && echo /sbin/modinfo) || ([ -x /usr/sbin/modinfo ] && echo /usr/sbin/modinfo) || true)
if [ -n "$MODINFO" ]; then
    "$MODINFO" -F vermagic kernel-open/nvidia_rs.ko
fi
sha256sum kernel-open/nvidia_rs.ko target/vm-module/nv_rs_edu_test.ko
exit $rc
