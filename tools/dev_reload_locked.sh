#!/bin/sh
# The run of tools/dev_reload.sh, which starts this under the lock of the host.
# Do not start it by hand. What it does, and its exit statuses, are explained there.
set -u

[ "${1:-}" = --lock-held ] && [ -n "${NV_RS_LOCK_RUN:-}" ] || { echo "refusing: start tools/dev_reload.sh, which takes the lock of the host" >&2; exit 2; }
shift

. tools/dev_reload_device.sh
. tools/to_end.sh
LOCK_FILE=/run/nv-rs-dev-reload.lock
# For each command that changes a module or the binding of a GPU. It keeps the second lock itself, so no other run
# starts before it is over, also when nothing of this script is left. to_end is for the moment until it has that lock.
change() {
    to_end sudo python3 tools/with_child_lock.py "$LOCK_FILE" "$NV_RS_LOCK_RUN" "$@"
}
# Whoever starts this by hand has no token of a run that holds the lock. Refused before the first step.
change true || { echo "refusing: this run does not have $LOCK_FILE, or sudo failed; start tools/dev_reload.sh" >&2; exit 2; }
KO=kernel-open/nvidia_rs.ko
# A leading name=value is a module parameter, not the module path.
case "${1:-}" in ""|*=*) ;; *) KO=$1; shift ;; esac
KO_DIR=$(dirname "$KO")
HELPER_KO="$KO_DIR/nvidia_rs_dma_retention.ko"
MODESET_KO="$KO_DIR/nvidia_rs_modeset.ko"
DRM_KO="$KO_DIR/nvidia_rs_drm.ko"
set -- "pci_target=$NV_RS_DEV_RELOAD_BDF" runtime_engines=1 "$@"
STAMP=$(date '+%Y-%m-%d %H:%M:%S')

for f in "$KO" "$HELPER_KO"; do
    [ -f "$f" ] || { echo "missing $f (make CONFIG_DEBUG_INFO_BTF_MODULES= modules)"; exit 2; }
done

STAGE_DIR=
REPORT_REMOVED_BRIDGES_ON_EXIT=0
RESTORE_PERSIST_ON_EXIT=0
CORE_DOWN=0
on_exit() {
    exit_rc=$?
    trap - 0
    if [ "$REPORT_REMOVED_BRIDGES_ON_EXIT" -ne 0 ]; then
        report_removed_bridges
    fi
    if [ "$CORE_DOWN" -ne 0 ]; then
        report_core_down
    fi
    if [ "$RESTORE_PERSIST_ON_EXIT" -ne 0 ]; then
        restore_persistence || { [ "$exit_rc" -ne 0 ] || exit_rc=1; }
    fi
    [ -z "$STAGE_DIR" ] || rm -rf "$STAGE_DIR"
    exit "$exit_rc"
}
trap on_exit 0
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# The GPUs on nvidia_rs apart from the selected one, in every PCI domain.
other_gpus() {
    for d in /sys/bus/pci/drivers/nvidia_rs/*:*:*.*; do
        [ ! -e "$d" ] || [ "${d##*/}" = "$NV_RS_DEV_RELOAD_BDF" ] || printf ' %s' "${d##*/}"
    done
}

# Only now, under the lock: until then dual_gpu_parity.py could still leave another GPU bound.
OTHERS=$(other_gpus)
[ -z "$OTHERS" ] || { echo "refusing: nvidia_rs is also bound to$OTHERS; only $NV_RS_DEV_RELOAD_BDF is allowed"; exit 2; }

bridge_ko() {
    # install.sh copies every module flat into its install directory; a source tree builds
    # each bridge in its own subdirectory.
    if [ -f "$KO_DIR/$1.ko" ]; then
        echo "$KO_DIR/$1.ko"
        return
    fi
    case "$1" in
    nvidia_rs_uvm_bridge) echo "$KO_DIR/uvm_bridge/$1.ko" ;;
    nvidia_rs_modeset_bridge) echo "$KO_DIR/modeset_bridge/$1.ko" ;;
    esac
}

# A module removed before a later unload is refused goes back next to the old core/modeset,
# so it must come from a file of the loaded generation: a rebuilt copy may not match the
# loaded ABI. Searches the installed/DKMS path (modinfo -n) and the supplied build path,
# copies the matching file into the per-run staging directory, and re-verifies srcversion on
# the private copy so a concurrent rebuild cannot invalidate the rollback file.
snapshot_loaded_ko() {
    mod=$1
    fallback=$2
    dest_dir=$3
    want=$(cat "/sys/module/$mod/srcversion" 2>/dev/null) || return 0
    [ -n "$want" ] || return 0
    for src in "$(modinfo -n "$mod" 2>/dev/null)" "$fallback"; do
        [ -f "$src" ] || continue
        got=$(modinfo -F srcversion "$src" 2>/dev/null) && [ "$got" = "$want" ] || continue
        dest="$dest_dir/$(basename "$src")"
        if cp "$src" "$dest" 2>/dev/null &&
           got=$(modinfo -F srcversion "$dest" 2>/dev/null) && [ "$got" = "$want" ]; then
            echo "$dest"
            return 0
        fi
        rm -f "$dest"
    done
}

stage_new_ko() {
    if ! cp "$1" "$2"; then
        echo "cannot snapshot $1 before reload; no reload attempted" >&2
        exit 1
    fi
}

# Verify that all staged replacement modules came from one undisturbed build and match each
# other's vermagic and exported/imported nv_rs_* ELF symbols and modversion CRCs before any
# service is stopped or module unloaded.
verify_staged_pair_unchanged() {
    if ! cmp -s "$1" "$2"; then
        echo "refusing: $1 changed while staging replacement modules; retry after the build finishes" >&2
        exit 1
    fi
}

check_staged_pair() {
    consumer=$1
    shift
    if ! python3 -I tools/check_module_pair.py "$consumer" "$@"; then
        echo "refusing: staged $(basename "$consumer") failed ABI check against staged provider(s); no reload attempted" >&2
        exit 1
    fi
}

verify_staged_set() {
    verify_staged_pair_unchanged "$KO" "$KO_SNAP"
    verify_staged_pair_unchanged "$HELPER_KO" "$HELPER_SNAP"
    set -- "$KO_SNAP" "$HELPER_SNAP"
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        verify_staged_pair_unchanged "$MODESET_KO" "$MODESET_SNAP"
        set -- "$@" "$MODESET_SNAP"
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        verify_staged_pair_unchanged "$DRM_KO" "$DRM_SNAP"
        set -- "$@" "$DRM_SNAP"
    fi
    for b in $BRIDGES; do
        verify_staged_pair_unchanged "$(bridge_ko "$b")" "$STAGE_DIR/new/$b.ko"
        set -- "$@" "$STAGE_DIR/new/$b.ko"
    done
    command -v readelf >/dev/null 2>&1 || {
        echo "refusing: readelf is needed to validate staged ELF modules; no reload attempted" >&2
        exit 1
    }
    for f in "$@"; do
        if [ "$(head -c 4 "$f" 2>/dev/null | od -An -tx1 | tr -d ' \n')" != 7f454c46 ]; then
            echo "refusing: staged $(basename "$f") is not an ELF object; no reload attempted" >&2
            exit 1
        fi
        diag=$(LC_ALL=C readelf -SW "$f" 2>&1) || {
            echo "refusing: staged $(basename "$f") is not a valid ELF object; no reload attempted" >&2
            exit 1
        }
        case "$diag" in
        *Error:*)
            echo "refusing: staged $(basename "$f") has an unreadable section table; no reload attempted" >&2
            exit 1
            ;;
        esac
        if ! printf '%s\n' "$diag" | grep -q '[[:space:]]SYMTAB[[:space:]]'; then
            echo "refusing: staged $(basename "$f") is missing a symbol table; no reload attempted" >&2
            exit 1
        fi
    done
    core_vm=$(modinfo -F vermagic "$KO_SNAP" 2>/dev/null) || core_vm=
    for snap in "$@"; do
        [ "$snap" != "$KO_SNAP" ] || continue
        dep_vm=$(modinfo -F vermagic "$snap" 2>/dev/null) || dep_vm=
        if [ -n "$core_vm" ] || [ -n "$dep_vm" ]; then
            if [ "$dep_vm" != "$core_vm" ]; then
                echo "refusing: staged $(basename "$snap") vermagic ($dep_vm) does not match $(basename "$KO_SNAP") ($core_vm); no reload attempted" >&2
                exit 1
            fi
        fi
    done
    [ -f tools/check_module_pair.py ] || {
        echo "refusing: missing tools/check_module_pair.py to check staged nv_rs_* symbols and modversion CRCs; no reload attempted" >&2
        exit 1
    }
    check_staged_pair "$KO_SNAP" "$HELPER_SNAP"
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        check_staged_pair "$MODESET_SNAP" "$KO_SNAP"
    fi
    if [ "$RELOAD_DRM" -ne 0 ]; then
        if [ "$RELOAD_MODESET" -ne 0 ]; then
            check_staged_pair "$DRM_SNAP" "$KO_SNAP" "$MODESET_SNAP"
        else
            check_staged_pair "$DRM_SNAP" "$KO_SNAP"
        fi
    fi
    for b in $BRIDGES; do
        check_staged_pair "$STAGE_DIR/new/$b.ko" "$KO_SNAP"
    done
}

RELOAD_MODESET=0
RELOAD_DRM=0
MODESET_ARGS=""
DRM_ARGS=""

read_bool_param() {
    if [ -r "$1" ]; then
        case "$(cat "$1" 2>/dev/null)" in
            Y|y|1) echo 1 ;;
            N|n|0) echo 0 ;;
        esac
    fi
}

# Carry the live UVM sysfs compatibility setting either way (default on, opt-out =0). An
# explicit uvm_sysfs_compat=... argument overrides it and is not duplicated.
have_uvm_param=0
for a in "$@"; do
    case "$a" in uvm_sysfs_compat=*) have_uvm_param=1 ;; esac
done
if [ "$have_uvm_param" = 0 ]; then
    v=$(read_bool_param /sys/module/nvidia_rs/parameters/uvm_sysfs_compat)
    [ -z "$v" ] || set -- "uvm_sysfs_compat=$v" "$@"
fi

if [ -e /sys/module/nvidia_rs_modeset ]; then
    [ -f "$MODESET_KO" ] || { echo "missing $MODESET_KO (needed to reload loaded nvidia_rs_modeset)"; exit 2; }
    RELOAD_MODESET=1
    for p in virtual_display modeset_sysfs_compat; do
        v=$(read_bool_param "/sys/module/nvidia_rs_modeset/parameters/$p")
        [ -n "$v" ] && MODESET_ARGS="$MODESET_ARGS $p=$v"
    done
    if [ -r /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb ]; then
        v=$(cat /sys/module/nvidia_rs_modeset/parameters/max_alloc_mb 2>/dev/null)
        case "$v" in ''|*[!0-9]*) ;; *) MODESET_ARGS="$MODESET_ARGS max_alloc_mb=$v" ;; esac
    fi
fi

if [ -e /sys/module/nvidia_rs_drm ]; then
    [ -f "$DRM_KO" ] || { echo "missing $DRM_KO (needed to reload loaded nvidia_rs_drm)"; exit 2; }
    RELOAD_DRM=1
    for p in modeset fbdev compat_drm_name; do
        v=$(read_bool_param "/sys/module/nvidia_rs_drm/parameters/$p")
        [ -n "$v" ] && DRM_ARGS="$DRM_ARGS $p=$v"
    done
fi

# install.sh also loads the optional UVM/modeset bridges. Each holds a reference on nvidia_rs,
# so the core cannot be removed while one is loaded: unload them before teardown starts and
# load the rebuilt ones after the new core is in.
# A module stacked on a bridge (for example a stock nvidia-uvm) would make its rmmod fail
# after teardown has started, so refuse before anything is touched.
BRIDGES=
for b in nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge; do
    [ -e "/sys/module/$b" ] || continue
    [ -f "$(bridge_ko "$b")" ] || { echo "missing $(bridge_ko "$b") (needed to reload loaded $b)"; exit 2; }
    users=
    for h in "/sys/module/$b/holders"/*; do
        [ -e "$h" ] && users="$users ${h##*/}"
    done
    [ -z "$users" ] || { echo "refusing: $b is in use by:$users (unload those first)"; exit 2; }
    BRIDGES="$BRIDGES $b"
done
# Any other module on the core (for example nvidia_rs_peermem) is not reloaded here and would
# make the core rmmod fail after the GPU is unbound.
users=
for h in /sys/module/nvidia_rs/holders/*; do
    [ -e "$h" ] || continue
    case "${h##*/}" in
    nvidia_rs_drm|nvidia_rs_modeset|nvidia_rs_uvm_bridge|nvidia_rs_modeset_bridge) ;;
    *) users="$users ${h##*/}" ;;
    esac
done
[ -z "$users" ] || { echo "refusing: nvidia_rs is in use by:$users (unload those first)"; exit 2; }

# Puts back the bridges this run removed, from snapshotted files of the loaded generation,
# while the old core is still in. A bridge without such a file is reported instead of
# loading the rebuilt one.
restore_removed_bridges() {
    for r in $REMOVED_BRIDGES; do
        case "$r" in
        nvidia_rs_uvm_bridge) f=$UVM_BRIDGE_OLD_SNAP ;;
        *) f=$MODESET_BRIDGE_OLD_SNAP ;;
        esac
        if [ -z "$f" ]; then
            echo "$r was unloaded and no module file matches the loaded build; load it again by hand" >&2
        else
            change insmod "$f" || echo "failed to restore $r from $f; load it again by hand" >&2
        fi
    done
    # Each bridge is back or was named above.
    REMOVED_BRIDGES=
}

# Bridges this run unloaded that are still out. Named on every exit after teardown starts,
# because a later run only finds bridges that are loaded. Only reports; loads nothing.
report_removed_bridges() {
    [ -z "$REMOVED_BRIDGES" ] || echo "left unloaded:$REMOVED_BRIDGES (load them again by hand)" >&2
}

# Named on every exit between the unload of the old core and the load of the new one. nvidia-persistenced stays
# stopped then: without a core there is nothing for it to open.
report_core_down() {
    echo "no nvidia_rs is loaded now" >&2
    [ "$PERSISTED" -eq 0 ] || echo "left stopped: nvidia-persistenced" >&2
    # shellcheck disable=SC2086
    [ -z "$SAVED_ALIASES" ] || echo "left unbound in /dev:" $SAVED_ALIASES >&2
    display=
    [ "$RELOAD_MODESET" -eq 0 ] || display="$display nvidia_rs_modeset"
    [ "$RELOAD_DRM" -eq 0 ] || display="$display nvidia_rs_drm"
    [ -z "$display" ] || echo "left unloaded:$display" >&2
}

sh tools/dev_health.sh pre || { echo "health check failed: no reload attempted"; exit 1; }

# Snapshot all replacement and loaded-generation rollback modules into a private per-run
# directory before stopping services or unloading anything, so a concurrent rebuild cannot
# mix mismatched modeset/DRM builds or overwrite rollback copies mid-reload.
STAGE_DIR=$(mktemp -d "${TMPDIR:-/tmp}/nv-rs-dev-reload.XXXXXX") || {
    echo "cannot create staging directory; no reload attempted" >&2
    exit 1
}
mkdir -p "$STAGE_DIR/new" "$STAGE_DIR/old" || {
    echo "cannot prepare staging directory; no reload attempted" >&2
    exit 1
}
KO_SNAP="$STAGE_DIR/new/$(basename "$KO")"
stage_new_ko "$KO" "$KO_SNAP"
HELPER_SNAP="$STAGE_DIR/new/nvidia_rs_dma_retention.ko"
stage_new_ko "$HELPER_KO" "$HELPER_SNAP"
MODESET_SNAP=
DRM_SNAP=
DRM_OLD_SNAP=
UVM_BRIDGE_OLD_SNAP=
MODESET_BRIDGE_OLD_SNAP=
if [ "$RELOAD_MODESET" -ne 0 ]; then
    MODESET_SNAP="$STAGE_DIR/new/nvidia_rs_modeset.ko"
    stage_new_ko "$MODESET_KO" "$MODESET_SNAP"
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    DRM_SNAP="$STAGE_DIR/new/nvidia_rs_drm.ko"
    stage_new_ko "$DRM_KO" "$DRM_SNAP"
    DRM_OLD_SNAP=$(snapshot_loaded_ko nvidia_rs_drm "$DRM_KO" "$STAGE_DIR/old")
fi
for b in $BRIDGES; do
    stage_new_ko "$(bridge_ko "$b")" "$STAGE_DIR/new/$b.ko"
    case "$b" in
    nvidia_rs_uvm_bridge)
        UVM_BRIDGE_OLD_SNAP=$(snapshot_loaded_ko "$b" "$(bridge_ko "$b")" "$STAGE_DIR/old") ;;
    nvidia_rs_modeset_bridge)
        MODESET_BRIDGE_OLD_SNAP=$(snapshot_loaded_ko "$b" "$(bridge_ko "$b")" "$STAGE_DIR/old") ;;
    esac
done
verify_staged_set

# state() of tools/dma_retention.py: free, retained or unknown. The arguments are the modules that may use the helper.
helper_state() {
    found=$(python3 -I tools/dma_retention.py /sys/module/nvidia_rs_dma_retention "$@") || found=
    case "$found" in
    free|retained) echo "$found" ;;
    *) echo unknown ;;
    esac
}

helper_srcversion() {
    cat /sys/module/nvidia_rs_dma_retention/srcversion 2>/dev/null
}

HELPER_OLD_ID=
if [ -e /sys/module/nvidia_rs_dma_retention ]; then
    if [ -e /sys/module/nvidia_rs ]; then
        state=$(helper_state nvidia_rs)
    else
        state=$(helper_state)
    fi
    if [ "$state" = unknown ]; then
        echo "refusing: cannot tell whether nvidia_rs_dma_retention holds a retained PCI claim; no reload attempted" >&2
        exit 1
    fi
    # It has to stay if it holds a claim, and the unbind below can leave one.
    if [ "$state" = retained ] || [ -e /sys/module/nvidia_rs ]; then
        helper_old=$(snapshot_loaded_ko nvidia_rs_dma_retention "$HELPER_KO" "$STAGE_DIR/old")
        [ -z "$helper_old" ] || HELPER_OLD_ID=$(modinfo -F srcversion "$helper_old" 2>/dev/null) || HELPER_OLD_ID=
        if [ -n "$HELPER_OLD_ID" ]; then
            check_staged_pair "$KO_SNAP" "$helper_old"
        elif [ "$state" = retained ]; then
            echo "refusing: nvidia_rs_dma_retention holds a retained PCI claim, so it has to stay until a reboot, and no module file shows that the new core fits it; no reload attempted" >&2
            exit 1
        elif [ -n "$(helper_srcversion)" ]; then
            echo "refusing: no module file matches the loaded nvidia_rs_dma_retention, so nothing shows that the new core fits it if it has to stay; unload nvidia_rs and then the helper by hand first" >&2
            exit 1
        fi
    fi
fi

holders() {
    for p in /proc/[0-9]*; do
        if sudo ls -l "$p/fd" 2>/dev/null | grep -Eq 'nvidia-rs|/dev/nvidia(ctl|[0-9]|-uvm|-modeset)'; then
            echo "  ${p#/proc/} $(cat "$p/comm" 2>/dev/null)"
        fi
    done
}

rmmod_wait() {
    mod="$1"
    change rmmod "$mod" &
    RMMOD=$!
    i=0
    while kill -0 "$RMMOD" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
    if kill -0 "$RMMOD" 2>/dev/null; then
        echo "rmmod $mod has not returned after 60 s."
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 124
    fi
    wait "$RMMOD" || {
        echo "rmmod $mod failed"
        sudo journalctl -k --no-pager --since "$STAMP" | tail -20
        return 1
    }
    [ -e "/sys/module/$mod" ] && { echo "$mod is still loaded"; return 1; }
    return 0
}

apply_saved_aliases() (
    mode=$1
    set -f
    # The helper only emits validated basenames; keep splitting local to this subshell.
    # shellcheck disable=SC2086
    set -- $SAVED_ALIASES
    sudo bash tools/bind_dev_nodes.sh "$mode" --only "$@"
)

# Another GPU can have been bound by hand since the check under the lock, and rmmod would take it too.
stop_if_shared() {
    OTHERS=$(other_gpus)
    [ -n "$OTHERS" ] || return 0
    echo "refusing: nvidia_rs is now also bound to$OTHERS; not attempting $1." >&2
    [ "$RELOAD_DRM$RELOAD_MODESET" = 00 ] || echo "the display modules were unloaded; load them again by hand" >&2
    restore_removed_bridges
    [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
    restore_persistence || :
    exit 1
}

stop_persistence() {
    command -v systemctl >/dev/null 2>&1 || return 0
    load_state=$(systemctl show -p LoadState --value nvidia-persistenced) || return 1
    case "$load_state" in
        loaded|masked|not-found) ;;
        *) return 1 ;;
    esac
    # Removing or masking a unit file does not stop an already active daemon.
    activity=$(systemctl show -p ActiveState --value nvidia-persistenced) || return 1
    case "$activity" in
        inactive|failed) return 0 ;;
        active) [ "$load_state" = loaded ] || return 1 ;;
        *) return 1 ;;
    esac
    # A timed-out stop job may still be running. Never race it with teardown or restart.
    if ! sudo timeout --kill-after=5s 30s systemctl stop nvidia-persistenced; then
        echo "nvidia-persistenced was active before reload. A retry cannot recover that state." >&2
        echo "Wait for the stop job to finish, then restore and verify the service before retrying." >&2
        return 1
    fi
    PERSISTED=1
}

restore_persistence() {
    [ "$PERSISTED" -ne 0 ] || return 0
    PERSISTED=0
    # A daemon start can open GPU nodes, so recheck passive host safety first.
    if ! sh tools/dev_health.sh pre; then
        echo "unsafe host during persistence restoration; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # The pre-load check allows a missing core. Restoration requires a live one.
    if ! core_state=$(cat /sys/module/nvidia_rs/initstate 2>/dev/null) ||
       [ "$core_state" != live ]; then
        echo "nvidia_rs is not live; not restarting nvidia-persistenced" >&2
        return 1
    fi
    # Bound the client wait. A timed-out systemd job may still be active;
    # fail closed without probing GPU nodes or retrying the start.
    sudo timeout --kill-after=5s 30s systemctl start nvidia-persistenced 2>/dev/null
    start_rc=$?
    if [ "$start_rc" -eq 124 ] || [ "$start_rc" -eq 137 ]; then
        echo "persistence start timed out; systemd job may still be running; not probing GPU" >&2
        return 1
    fi
    if [ "$start_rc" -ne 0 ] ||
       ! systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
        echo "failed to restore nvidia-persistenced" >&2
        return 1
    fi
}

PERSISTED=0
SAVED_ALIASES=
REMOVED_BRIDGES=
if [ -e /sys/module/nvidia_rs ]; then
    SAVED_ALIASES=$(sudo bash tools/bind_dev_nodes.sh --list-bound) || {
        echo "cannot snapshot device aliases; no reload attempted" >&2
        exit 1
    }
    stop_persistence || {
        echo "cannot safely stop nvidia-persistenced; aborting before device teardown" >&2
        exit 1
    }
    H=$(holders)
    if [ -n "$H" ]; then
        echo "these processes hold nvidia_rs nodes; close them first:"
        echo "$H"
        # Nothing was torn down yet: put the service back through the guarded restore path.
        restore_persistence || :
        exit 1
    fi
    # The standard-path aliases keep the old inodes across a reload; drop them now and rebind after insmod.
    if ! apply_saved_aliases --unbind; then
        echo "failed to unbind /dev/nvidia* node aliases; aborting reload" >&2
        if [ -n "$SAVED_ALIASES" ]; then
            apply_saved_aliases --bind || echo "failed to restore saved aliases after unbind failure" >&2
        fi
        # No module teardown has started; restore the original service intent.
        restore_persistence || :
        exit 1
    fi
    REPORT_REMOVED_BRIDGES_ON_EXIT=1
    for b in $BRIDGES; do
        rmmod_rc=0
        rmmod_wait "$b" || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A user of the bridge (e.g. a stock nvidia-uvm/nvidia-modeset) keeps it loaded.
            [ "$rmmod_rc" -ne 124 ] || exit 1
            restore_removed_bridges
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restore_persistence || :
            exit 1
        fi
        REMOVED_BRIDGES="$REMOVED_BRIDGES $b"
    done
    if [ "$RELOAD_DRM" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_drm || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            # A timed-out worker may still unregister devices; do not race it.
            [ "$rmmod_rc" -ne 124 ] || exit 1
            restore_removed_bridges
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restore_persistence || :
            exit 1
        fi
    fi
    if [ "$RELOAD_MODESET" -ne 0 ]; then
        rmmod_rc=0
        rmmod_wait nvidia_rs_modeset || rmmod_rc=$?
        if [ "$rmmod_rc" -ne 0 ]; then
            [ "$rmmod_rc" -ne 124 ] || exit 1
            if [ "$RELOAD_DRM" -ne 0 ] && [ -e /sys/module/nvidia_rs_modeset ]; then
                if [ -z "$DRM_OLD_SNAP" ]; then
                    echo "nvidia_rs_drm was unloaded and no module file matches the loaded build; load it again by hand" >&2
                else
                    # shellcheck disable=SC2086
                    change insmod "$DRM_OLD_SNAP" $DRM_ARGS || echo "failed to restore nvidia_rs_drm from $DRM_OLD_SNAP after nvidia_rs_modeset rmmod failure" >&2
                fi
            fi
            restore_removed_bridges
            [ -z "$SAVED_ALIASES" ] || apply_saved_aliases --bind
            restore_persistence || :
            exit 1
        fi
    fi
    stop_if_shared "unbind, rmmod or insmod"
    d=/sys/bus/pci/drivers/nvidia_rs/$NV_RS_DEV_RELOAD_BDF
    if [ -e "$d" ]; then
        echo "${d##*/}" | change tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null &
        UNBIND=$!
        i=0
        while kill -0 "$UNBIND" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 1; i=$((i + 1)); done
        if kill -0 "$UNBIND" 2>/dev/null; then
            echo "unbind of ${d##*/} has not returned after 60 s; not attempting rmmod or insmod."
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
        if ! wait "$UNBIND" || [ -e "$d" ]; then
            echo "unbind of ${d##*/} failed; not attempting rmmod or insmod." >&2
            sudo journalctl -k --no-pager --since "$STAMP" | tail -20
            exit 1
        fi
    fi
    stop_if_shared "rmmod or insmod"
    rmmod_rc=0
    rmmod_wait nvidia_rs || rmmod_rc=$?
    if [ "$rmmod_rc" -ne 0 ]; then
        # A refused rmmod leaves the old core live, so its bridges can go back.
        if [ "$rmmod_rc" -ne 124 ] && [ "$(cat /sys/module/nvidia_rs/initstate 2>/dev/null)" = live ]; then
            restore_removed_bridges
        fi
        exit 1
    fi
    CORE_DOWN=1
fi

state=free
[ ! -e /sys/module/nvidia_rs_dma_retention ] || state=$(helper_state)
if [ "$state" = unknown ]; then
    echo "not loading the new core: cannot tell whether nvidia_rs_dma_retention holds a retained PCI claim" >&2
    exit 1
fi
HELPER_INSERTED=0
if [ "$state" = retained ]; then
    helper_id=$(helper_srcversion) || helper_id=
    if [ -z "$helper_id" ] || [ "$helper_id" != "$HELPER_OLD_ID" ]; then
        echo "not loading the new core: nvidia_rs_dma_retention holds a retained PCI claim, so it has to stay until a reboot, and is not known to fit" >&2
        exit 1
    fi
    echo "keeping the loaded nvidia_rs_dma_retention" >&2
else
    if [ -e /sys/module/nvidia_rs_dma_retention ]; then
        rmmod_wait nvidia_rs_dma_retention || exit 1
    fi
    change insmod "$HELPER_SNAP" || { echo "insmod $HELPER_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
    HELPER_INSERTED=1
fi
change insmod "$KO_SNAP" "$@" || {
    echo "insmod failed"
    sudo journalctl -k --no-pager --since "$STAMP" | tail -30
    if [ "$HELPER_INSERTED" -eq 1 ] && [ ! -e /sys/module/nvidia_rs ]; then
        rmmod_wait nvidia_rs_dma_retention || echo "nvidia_rs_dma_retention stays loaded" >&2
    fi
    exit 1
}
CORE_DOWN=0
# Once the replacement core is loaded, every later exit restores the original
# persistence-service intent, even if display, alias or health checks fail.
RESTORE_PERSIST_ON_EXIT=1
# A bridge is optional: if one fails to load, still bring back the display modules and aliases,
# then report the failure.
BRIDGE_FAILED=
for b in $BRIDGES; do
    change insmod "$STAGE_DIR/new/$b.ko" || {
        echo "insmod $(bridge_ko "$b") failed"
        sudo journalctl -k --no-pager --since "$STAMP" | tail -30
        BRIDGE_FAILED="$BRIDGE_FAILED $b"
    }
done
REMOVED_BRIDGES=$BRIDGE_FAILED
if [ "$RELOAD_MODESET" -ne 0 ]; then
    # shellcheck disable=SC2086
    change insmod "$MODESET_SNAP" $MODESET_ARGS || { echo "insmod $MODESET_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
if [ "$RELOAD_DRM" -ne 0 ]; then
    # shellcheck disable=SC2086
    change insmod "$DRM_SNAP" $DRM_ARGS || { echo "insmod $DRM_KO failed"; sudo journalctl -k --no-pager --since "$STAMP" | tail -30; exit 1; }
fi
UDEV_FAILED=0
if ! sudo udevadm settle; then
    echo "udev settle failed" >&2
    UDEV_FAILED=1
fi
# Restore requested aliases before reporting a settle failure.
if [ -n "$SAVED_ALIASES" ]; then
    apply_saved_aliases --bind || { echo "failed to rebind /dev/nvidia* node aliases" >&2; exit 1; }
fi
sudo journalctl -k --no-pager --since "$STAMP" -g 'nvidia_rs' | grep -v 'TRACE' | tail -40
if [ -e /dev/nvidia-modeset ]; then
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm /dev/nvidia-modeset 2>&1
else
    ls -l /dev/nvidiactl /dev/nvidia0 /dev/nvidia-uvm 2>&1
fi
# Restore before probing; a failed/timed-out probe must not reopen GPU nodes.
restore_persistence || exit 1
REPORT_REMOVED_BRIDGES_ON_EXIT=0
RESTORE_PERSIST_ON_EXIT=0
[ -z "$BRIDGE_FAILED" ] || { echo "reloaded without:$BRIDGE_FAILED (load them again by hand)" >&2; exit 1; }
[ "$UDEV_FAILED" -eq 0 ] || exit 3
sh tools/dev_health.sh post
