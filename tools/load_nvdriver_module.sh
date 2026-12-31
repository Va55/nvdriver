#!/bin/sh
set -eu

tool_path=$0
if [ -L "$tool_path" ]; then
    tool_path=$(readlink -f "$tool_path")
fi
tool_dir=$(dirname "$tool_path")
if [ -r "$tool_dir/dma_retention_module.sh" ]; then
    # shellcheck source=/dev/null
    . "$tool_dir/dma_retention_module.sh"
fi

require_helper() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "ABORT: nvdriver loader helper $1 is not available in $tool_dir/dma_retention_module.sh." >&2
        exit 1
    fi
}

case "${1:-}" in
    --check-tools)
        for tool in modprobe modinfo objcopy; do
            if ! command -v "$tool" >/dev/null 2>&1; then
                echo "ABORT: nvdriver requires $tool in the loader PATH." >&2
                exit 1
            fi
        done
        if command -v activation_modprobe_config >/dev/null 2>&1; then
            activation_modprobe_config >/dev/null
        elif ! modprobe -c >/dev/null; then
            echo "ABORT: nvdriver requires modprobe with configuration dump support (-c)." >&2
            exit 1
        fi
        exit ;;
    --check-pair)
        if [ "$#" -lt 3 ]; then
            echo "ABORT: --check-pair requires <core.ko> <kernel-release>." >&2
            exit 2
        fi
        retention="$(dirname "$2")/nvidia_rs_dma_retention.ko"
        for image in "$2" "$retention"; do
            if [ ! -f "$image" ] || [ ! -r "$image" ]; then
                echo "ABORT: cannot read module image $image." >&2
                exit 1
            fi
        done
        for image in "$2" "$retention"; do
            vermagic=$(modinfo -F vermagic "$image")
            if [ "${vermagic%% *}" != "$3" ]; then
                echo "ABORT: $image targets kernel ${vermagic%% *}. Expected $3." >&2
                exit 1
            fi
        done
        exit 0 ;;
    --locked) shift ;;
    "")
        echo "ABORT: missing nvdriver loader mode or module path." >&2
        exit 2 ;;
    *)
        if [ "$1" = --modprobe ]; then
            [ "${2:-}" = --rollback-snapshot ] && [ "$#" -ge 3 ] && [ -n "$3" ] || exit 2
        fi
        if [ "${NVDRIVER_MODPROBE_LOCKED:-0}" != 1 ]; then
            require_helper acquire_dma_retention_lock
            acquire_dma_retention_lock
        fi
        ;;
esac

if [ "$#" -lt 1 ]; then
    echo "ABORT: missing nvdriver loader mode or module path." >&2
    exit 2
fi

mode=$1
shift
case "$mode" in
    --modprobe)
        [ "${1:-}" = --rollback-snapshot ] && [ "$#" -ge 2 ] && [ -n "$2" ] || exit 2
        require_helper activation_verify_kmod_selection
        activation_verify_kmod_selection "$tool_dir"
        export NVDRIVER_MODPROBE_LOCKED=1 NVDRIVER_ACTIVATION_SNAPSHOT="$2"
        shift 2
        count=$#
        while [ "$count" -gt 0 ]; do
            arg=$1
            shift
            case "$arg" in
                *=*)
                    key=${arg%%=*}
                    val=${arg#*=}
                    case "$val" in
                        \"*\")
                            inner=${val#\"}
                            inner=${inner%\"}
                            case "$inner" in
                                *\"*)
                                    echo "ABORT: ambiguous quotes in module parameter $key." >&2
                                    exit 2 ;;
                            esac ;;
                        *\"*)
                            echo "ABORT: ambiguous quotes in module parameter $key." >&2
                            exit 2 ;;
                        *[[:space:]]*)
                            arg="$key=\"$val\"" ;;
                    esac ;;
            esac
            set -- "$@" "$arg"
            count=$((count - 1))
        done
        modprobe nvidia_rs "$@"
        ;;
    --verify-kmod)
        require_helper activation_verify_kmod_selection
        activation_verify_kmod_selection "$1"
        ;;
    --preflight-retention)
        require_helper activation_preflight_retention
        activation_preflight_retention "$@"
        ;;
    --snapshot)
        require_helper activation_snapshot_pair
        activation_snapshot_pair "$@"
        ;;
    --recover-pair)
        require_helper activation_restore_pair
        activation_restore_pair "$@"
        ;;
    --check-saved-core-options)
        require_helper activation_snapshot_root
        require_helper saved_module_parameters_match
        snap=$(activation_snapshot_root "$1")
        saved_module_parameters_match "$snap" nvidia_rs "${2:-}" "${3:-}"
        ;;
    --restore-desktop)
        require_helper restore_saved_desktop_modules
        restore_saved_desktop_modules "$1"
        ;;
    --replace-retention)
        require_helper activation_activate_snapshot
        activation_activate_snapshot "$@"
        ;;
    --staged|--retention)
        require_helper activation_load_staged
        activation_load_staged "$tool_dir" "$mode" "$@"
        ;;
    *)
        require_helper activation_load_from_path
        activation_load_from_path "$mode" "$@"
        ;;
esac
