#!/bin/sh
# Foundation helpers for DMA-retention sysfs state, policy, workspace, journal, and locking.

nvdriver_sysfs_module_root=${NVDRIVER_SYSFS_MODULE_ROOT:-/sys/module}
nvdriver_sysfs_pci_root=${NVDRIVER_SYSFS_PCI_ROOT:-/sys/bus/pci}
nvdriver_proc_root=${NVDRIVER_PROC_ROOT:-/proc}
nvdriver_activation_pending=${NVDRIVER_ACTIVATION_PENDING:-/run/nvdriver-activation.pending}
nvdriver_dma_retention_lock=${NVDRIVER_DMA_RETENTION_LOCK:-/run/nvdriver-dma-retention.lock}
nvdriver_default_rollback_workspace=${NVDRIVER_DEFAULT_ROLLBACK_WORKSPACE:-/run/nvdriver-core-rollback}
nvdriver_lock_attempts=${NVDRIVER_LOCK_ATTEMPTS:-10}
nvdriver_lock_retry_delay=${NVDRIVER_LOCK_RETRY_DELAY:-1}

activation_root() { if [ "${activation_via_sudo:-0}" = 1 ]; then sudo "$@"; else "$@"; fi; }

activation_identity() { [ -n "${1:-}" ] && activation_root sh -c 'if [ -e "$1" ] || [ -L "$1" ]; then stat -c "%d:%i" -- "$1"; else printf "%s\n" -; fi' _ "$1"; }

nvdriver_companion_modules() { printf '%s\n' nvidia_rs_uvm_bridge nvidia_rs_modeset_bridge nvidia_rs_peermem nvidia_rs_modeset nvidia_rs_drm; }

desktop_boot_uses_module_payload() { [ -f "$1" ] && grep -Fxq '# nvdriver desktop boot payload v1' "$1"; }

require_loaded_module_build_id() {
    [ -r "$nvdriver_sysfs_module_root/$1/notes/.note.gnu.build-id" ] || {
        echo "ABORT: the kernel does not expose the loaded $1 build ID in sysfs." >&2; return 2
    }
}

read_module_parameter() {
    parameter_value=$(activation_root cat -- "$1" && printf '.') || return
    parameter_value=${parameter_value%.}
    parameter_value=${parameter_value%'
'}
}

save_module_parameters() (
    mod_dir=$nvdriver_sysfs_module_root/$1 params_dir=$nvdriver_sysfs_module_root/$1/parameters
    [ -d "$2" ] || return 1
    entries=$(activation_root sh -c '
        test -d "$1" || exit 1
        if [ ! -e "$2" ] && [ ! -L "$2" ]; then exit 0; fi
        test -d "$2" && test -r "$2" && test -x "$2" && ls -1A -- "$2"
    ' _ "$mod_dir" "$params_dir") || return 1
    stage=$(mktemp -d "$2/.parameter.stage.XXXXXX") || return 1
    trap 'rm -rf -- "$stage"' EXIT
    printf '%s\n' "$entries" | while IFS= read -r name; do
        [ -n "$name" ] || continue
        activation_root test -r "$params_dir/$name" && activation_root cat -- "$params_dir/$name" > "$stage/parameter.$name" || exit 1
    done || return 1
    for f in "$stage"/parameter.*; do [ -f "$f" ] || continue; mv -f -- "$f" "$2/" || return 1; done
    for f in "$2"/parameter.*; do
        [ -f "$f" ] || continue
        printf '%s\n' "$entries" | grep -Fxq -- "${f##*/parameter.}" || rm -f -- "$f" || return 1
    done
)

saved_module_parameter_names() (
    [ -d "$1" ] && [ -r "$1" ] && [ -x "$1" ] || return 1
    skip_override=${2:-}; skip_override=${skip_override%%=*}
    skip_target=${3:-}; skip_target=${skip_target%%=*}
    for parameter in "$1"/parameter.*; do
        [ -f "$parameter" ] || continue
        name=${parameter##*/parameter.}
        case "$name" in sriov_reveal_armed|"$skip_override"|"$skip_target") continue ;; esac
        printf '%s\n' "$name"
    done
)

saved_module_parameters_match() (
    activation_root sh -c '
        test -d "$1" || exit 1
        if [ ! -e "$2" ] && [ ! -L "$2" ]; then exit 0; fi
        test -d "$2" && test -r "$2" && test -x "$2"
    ' _ "$nvdriver_sysfs_module_root/$2" "$nvdriver_sysfs_module_root/$2/parameters" || return 1
    names=$(saved_module_parameter_names "$1" "${3:-}" "${4:-}") || return
    for name in $names; do
        read_module_parameter "$1/parameter.$name" || return 1
        saved_value=$parameter_value
        read_module_parameter "$nvdriver_sysfs_module_root/$2/parameters/$name" || return 1
        [ "$saved_value" = "$parameter_value" ] || return 1
    done
    if [ -n "${3:-}" ] && [ "${3%%=*}" != "${4:+${4%%=*}}" ]; then
        read_module_parameter "$nvdriver_sysfs_module_root/$2/parameters/${3%%=*}" || return
        [ "$parameter_value" = "${3#*=}" ] || return 1
    fi
    if [ -n "${4:-}" ]; then
        read_module_parameter "$nvdriver_sysfs_module_root/$2/parameters/${4%%=*}" || return
        [ "$parameter_value" = "${4#*=}" ] || return 1
    fi
)

with_saved_module_parameters() (
    dir=$1 override=$2 target=$3
    shift 3
    names=$(saved_module_parameter_names "$dir" "$override" "$target") || return
    for name in $names; do
        read_module_parameter "$dir/parameter.$name" || return
        [ "$parameter_value" = '(null)' ] || set -- "$@" "$name=$parameter_value"
    done
    [ -z "$override" ] || set -- "$@" "$override"
    [ -z "$target" ] || set -- "$@" "$target"
    "$@"
)

retention_has_refcount() (
    read -r refs < "$nvdriver_sysfs_module_root/nvidia_rs_dma_retention/refcnt" || return 1
    [ "$refs" = "$1" ] || return 2
)

activation_core_has_id() (
    [ "$#" -eq 1 ] && [ -n "$1" ] || return 1
    param=$nvdriver_sysfs_module_root/nvidia_rs/parameters/activation_id
    kind=$(_activation_path_kind "$param") || return 2
    [ "$kind" = f ] || return 1
    loaded_id=$(activation_root cat -- "$param") || return 2
    [ "$loaded_id" = "$1" ]
)

activation_modprobe_config() {
    if ! modprobe -c; then
        echo "ABORT: nvdriver requires modprobe with configuration dump support (-c)." >&2
        return 1
    fi
}

validate_retention_policy_value() {
    if [ -n "$1" ] && { [ "${#1}" -ne 12 ] ||
        ! printf '%s\n' "$1" | LC_ALL=C grep -Eq '^[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]$'; }; then
        return 1
    fi
}

configured_retention_policy() (
    config=$(activation_modprobe_config) || return
    options=$(printf '%s\n' "$config" | awk '
        $1 == "options" && $2 ~ /^nvidia[-_]rs[-_]dma[-_]retention$/ {
            for (i = 3; i <= NF; i++) print $i
        }
    ') || return
    policy=
    set -f
    for option in $options "$@"; do
        case "$option" in \"*\") option=${option#\"}; option=${option%\"} ;; esac
        case "$option" in
            retained[_-]dma[_-]flr=*) value=${option#*=} ;;
            *) echo "ABORT: unsupported DMA retention option ${option%%=*}." >&2; return 1 ;;
        esac
        case "$value" in \"*\") value=${value#\"}; value=${value%\"} ;; esac
        if ! validate_retention_policy_value "$value"; then
            echo "ABORT: retained_dma_flr requires a PCI address or an empty value." >&2
            return 1
        fi
        policy="retained_dma_flr=$value"
    done
    [ -z "$policy" ] || printf '%s\n' "$policy"
)

apply_retention_policy() (
    [ "$#" -gt 0 ] || return 0
    case "$#:$1" in
        1:retained_dma_flr=*) value=${1#*=} ;;
        *) echo "ABORT: cannot apply the saved DMA retention policy to the running module." >&2; return 1 ;;
    esac
    validate_retention_policy_value "$value" || {
        echo "ABORT: cannot apply the saved DMA retention policy to the running module." >&2; return 1
    }
    parameter=$nvdriver_sysfs_module_root/nvidia_rs_dma_retention/parameters/retained_dma_flr
    read_module_parameter "$parameter" || return
    [ "$parameter_value" != "$value" ] || return 0
    printf '%s\000' "$value" | activation_root tee "$parameter" >/dev/null || return
    read_module_parameter "$parameter" || return
    [ "$parameter_value" = "$value" ]
)

activation_snapshot_root() { [ -n "${1:-}" ] && activation_root sh -c 'if [ -d "$1/current" ]; then printf "%s\n" "$1/current"; else printf "%s\n" "$1"; fi' _ "$1"; }

# shellcheck disable=SC2034
activation_new_identity() {
    _raw_activation_id=$(od -An -N16 -tx1 /dev/urandom) || return
    _new_activation_id=$(printf '%s' "$_raw_activation_id" | LC_ALL=C tr -d '[:space:]') || return
    [ "${#_new_activation_id}" -eq 32 ] && printf '%s\n' "$_new_activation_id" | LC_ALL=C grep -Eq '^[0-9a-f]{32}$' || return 1
    activation_id=$_new_activation_id
    restore_activation_id=restore-$activation_id
}

activation_pending_workspace() (
    owner=${1:-}
    record=$(activation_root cat -- "$nvdriver_activation_pending") || return
    profile=''; pid=''; instance=''; workspace=''
    if [ -z "$record" ]; then
        profile=install; workspace=$nvdriver_default_rollback_workspace
    else
        case "$record" in *'
'*) echo "ABORT: invalid nvdriver activation workspace." >&2; return 1 ;; esac
        read -r profile pid instance workspace <<RECORD
$record
RECORD
        printf '%s %s\n' "$pid" "$instance" | LC_ALL=C grep -Eq '^[0-9]+ (-|[0-9]+:[0-9]+)$' || {
            echo "ABORT: invalid nvdriver activation workspace." >&2; return 1
        }
        if [ "$pid" != "$$" ]; then
            current=$(activation_identity "$nvdriver_proc_root/$pid") || return
            if [ "$current" != - ] && [ "$current" = "$instance" ]; then
                echo "ABORT: an nvdriver activation is still running." >&2; return 1
            fi
        fi
    fi
    if [ "$profile" != "$owner" ]; then
        case "$profile" in
            install) echo "ABORT: an interrupted ./install.sh activation is pending; rerun ./install.sh to recover it first." >&2 ;;
            dev-reload) echo "ABORT: an interrupted development reload is pending; rerun tools/dev_reload.sh." >&2 ;;
            stage1) echo "ABORT: an interrupted Stage 1 reload is pending; rerun tools/reload_stage1.sh." >&2 ;;
            *) echo "ABORT: unrecognized nvdriver activation owner." >&2 ;;
        esac
        return 1
    fi
    case "$workspace" in
        /*) case "$workspace" in *[[:space:]]*) echo "ABORT: invalid nvdriver activation workspace." >&2; return 1 ;; esac
            printf '%s\n' "$workspace" ;;
        *) echo "ABORT: invalid nvdriver activation workspace." >&2; return 1 ;;
    esac
)

# shellcheck disable=SC2034
activation_configure_journal() {
    [ "$#" -le 2 ] || return 1
    case "${1:-}" in /*) case "$1" in *[[:space:]]*) return 1 ;; esac ;; *) return 1 ;; esac
    case "${2:-install}" in install|dev-reload|stage1) ;; *) return 1 ;; esac
    restore_dir=$1; activation_owner=${2:-install}; activation_pending=$nvdriver_activation_pending
    binding_snapshot=$restore_dir/pci-bindings; alias_snapshot=$restore_dir/device-aliases
    installation_snapshot=$restore_dir/module-installation; dependency_restore_pending=$restore_dir/depmod-pending
    disk_rollback_done=$restore_dir/disk-rollback-done; restored_core_snapshot=$restore_dir/restored-core-instance
    legacy_restore_pending=$restore_dir/legacy-restore-pending; configuration_snapshot=$restore_dir/configuration
    stock_modules_snapshot=$restore_dir/stock-modules; journal_version=v3; journal_kind=activation
}

activation_validate_journal() {
    case "${stage_dir:-}" in /*) ;; -) [ "${journal_kind:-}" = activation ] || return 1 ;; *) return 1 ;; esac
    case "${stage_dir:-}${staged_identity:-}${previous_identity:-}${previous_core_instance:-}${activation_id:-}${restore_activation_id:-}" in *[[:space:]]*) return 1 ;; esac
    if [ "${journal_kind:-}" = disk ]; then
        [ -z "${previous_core_instance:-}" ] && [ -z "${activation_id:-}" ] && [ -z "${restore_activation_id:-}" ] &&
            printf '%s %s\n' "${staged_identity:-}" "${previous_identity:-}" |
            LC_ALL=C grep -Eq '^[0-9]+:[0-9]+ (-|[0-9]+:[0-9]+)$'
        return
    fi
    [ "${journal_kind:-}" = activation ] || return 1
    if [ "$stage_dir" = - ]; then
        [ "${staged_identity:-}" = - ] && [ "${previous_identity:-}" = - ] &&
            printf '%s\n' "${previous_core_instance:-}" | LC_ALL=C grep -Eq '^(-|[0-9]+:[0-9]+)$'
    else
        printf '%s %s %s\n' "${staged_identity:-}" "${previous_identity:-}" "${previous_core_instance:-}" |
            LC_ALL=C grep -Eq '^[0-9]+:[0-9]+ (-|[0-9]+:[0-9]+) (-|[0-9]+:[0-9]+)$'
    fi &&
        [ -n "${activation_id:-}" ] && [ "${#activation_id}" -eq 32 ] &&
        [ "${restore_activation_id:-}" = "restore-$activation_id" ] &&
        printf '%s\n' "$activation_id" | LC_ALL=C grep -Eq '^[0-9a-f]{32}$'
}

activation_write_journal() (
    previous_core_instance=''; activation_id=''; restore_activation_id=''; extra=''; valid=1
    case "$#:${activation_owner:-}:${restore_dir:-}" in
        0:install:/*|0:dev-reload:/*|0:stage1:/*|1:install:/*|1:dev-reload:/*|1:stage1:/*)
            case "$restore_dir" in *[[:space:]]*) valid=0 ;; esac ;;
        *) valid=0 ;;
    esac
    [ -n "${installation_snapshot:-}" ] && [ -n "${activation_pending:-}" ] || valid=0
    if [ "$valid" -eq 1 ] && [ "${journal_kind:-}" = disk ]; then
        [ -z "${1:-}" ] || valid=0
    elif [ "$valid" -eq 1 ] && [ "${journal_kind:-}" = activation ]; then
        case "${1:-}" in ''|*'
'*) valid=0 ;; esac
        [ "$valid" -ne 1 ] || { IFS=' ' read -r previous_core_instance activation_id restore_activation_id extra <<RECORD
$1
RECORD
            [ -z "$extra" ] || valid=0; }
    else valid=0; fi
    if [ "$valid" -ne 1 ] || ! activation_validate_journal; then
        echo "ABORT: invalid nvdriver activation journal." >&2; return 1
    fi
    journal_line="v3 $journal_kind $stage_dir $staged_identity $previous_identity"
    [ "$journal_kind" = disk ] || journal_line="$journal_line $previous_core_instance $activation_id $restore_activation_id"
    journal_file=$installation_snapshot.$$
    if ! printf '%s\n' "$journal_line" | activation_root tee -- "$journal_file" >/dev/null ||
        ! activation_root mv -fT -- "$journal_file" "$installation_snapshot"; then
        activation_root rm -f -- "$journal_file" >/dev/null 2>&1 || :; return 1
    fi
    activation_root rm -f -- "$dependency_restore_pending" "$disk_rollback_done" \
        "$restored_core_snapshot" "$legacy_restore_pending" || return
    pending_file=$activation_pending.$$; pending_ok=0
    if [ "$activation_owner" = install ] && [ "$restore_dir" = "$nvdriver_default_rollback_workspace" ]; then
        if : | activation_root tee -- "$pending_file" >/dev/null; then pending_ok=1; fi
    elif process=$(activation_identity "$nvdriver_proc_root/$$") &&
        printf '%s %s %s %s\n' "$activation_owner" "$$" "$process" "$restore_dir" |
        activation_root tee -- "$pending_file" >/dev/null; then
        pending_ok=1
    fi
    if [ "$pending_ok" -ne 1 ] || ! activation_root mv -fT -- "$pending_file" "$activation_pending"; then
        activation_root rm -f -- "$pending_file" >/dev/null 2>&1 || :; return 1
    fi
)

activation_read_journal() {
    [ -n "${installation_snapshot:-}" ] || return 1
    _activation_journal=$(activation_root cat -- "$installation_snapshot" && printf '.') || return
    _activation_journal=${_activation_journal%.}; _activation_journal=${_activation_journal%'
'}
    case "$_activation_journal" in ''|*'
'*) echo "ABORT: unrecognized nvdriver activation journal." >&2; return 1 ;; esac
    journal_kind=activation; stage_dir=''; staged_identity=''; previous_identity=''
    previous_core_instance=''; activation_id=''; restore_activation_id=''; _extra=''
    case "$_activation_journal" in
        v3\ *) IFS=' ' read -r journal_version journal_kind stage_dir staged_identity previous_identity \
            previous_core_instance activation_id restore_activation_id _extra <<RECORD
$_activation_journal
RECORD
            ;;
        v2\ *) IFS=' ' read -r journal_version stage_dir staged_identity previous_identity \
            previous_core_instance activation_id restore_activation_id _extra <<RECORD
$_activation_journal
RECORD
            ;;
        /*) journal_version=v1
            IFS=' ' read -r stage_dir staged_identity previous_identity \
                previous_core_instance activation_id restore_activation_id _extra <<RECORD
$_activation_journal
RECORD
            restore_activation_id=${restore_activation_id:-restore-$activation_id} ;;
        *) journal_version=unknown ;;
    esac
    if [ "$journal_version" = unknown ] || [ -n "$_extra" ] || ! activation_validate_journal; then
        echo "ABORT: unrecognized nvdriver activation journal." >&2; return 1
    fi
}

activation_begin_journal() {
    case "${journal_kind:-}" in disk|activation) ;; *) return 1 ;; esac
    [ -n "${stage_dir:-}" ] || return 1
    if [ "$stage_dir" != - ]; then
        [ -n "${INSTALL_DIR:-}" ] || return 1
        previous_identity=$(activation_identity "$INSTALL_DIR") || return
        staged_identity=$(activation_identity "$stage_dir") || return
    else
        previous_identity=-; staged_identity=-
    fi
    if [ "$journal_kind" = disk ]; then
        activation_write_journal ""
    else
        [ -n "${restore_dir:-}" ] || return 1
        _snap_dir=$(activation_snapshot_root "$restore_dir") || return
        previous_core_instance=$(activation_root cat -- "$_snap_dir/core-instance") || return
        activation_new_identity || return
        activation_write_journal "$previous_core_instance $activation_id $restore_activation_id"
    fi
}

activation_check_previous_core() (
    if [ "${previous_core_instance:-}" = - ]; then
        core_kind=$(_activation_path_kind "$nvdriver_sysfs_module_root/nvidia_rs") || return
        [ "$core_kind" != d ] && return 0
    elif [ -n "${previous_core_instance:-}" ] && activation_previous_core_is_loaded; then
        return 0
    fi
    echo "ABORT: the loaded core differs from the activation snapshot." >&2
    return 1
)

activation_stage_transaction() {
    [ "$#" -gt 0 ] && [ -n "$1" ] || return 1
    activation_begin_journal || return
    if [ "$journal_kind" = activation ]; then
        activation_check_previous_core || return
    fi
    activation_publish_files || return
    "$@"
}

acquire_dma_retention_lock() {
    case "$#:${1:-}" in 0:|1:|1:--recovery) ;; *) echo "ABORT: invalid nvdriver lock arguments." >&2; return 1 ;; esac
    _lock_attempts=$nvdriver_lock_attempts
    case "$_lock_attempts" in ''|*[!0-9]*|0?*) echo "ABORT: invalid nvdriver lock attempts." >&2; return 1 ;; esac
    case "$nvdriver_lock_retry_delay" in ''|*[!0-9.]*|*.*.*|.*|*.) echo "ABORT: invalid nvdriver lock retry delay." >&2; return 1 ;; esac
    _lock_path=$nvdriver_dma_retention_lock
    [ -n "$_lock_path" ] && [ ! -L "$_lock_path" ] || { echo "ABORT: invalid nvdriver lock path." >&2; return 1; }
    (umask 077; : >> "$_lock_path") && chmod 0600 -- "$_lock_path" || return 1
    exec 8< "$_lock_path"
    until flock -x -n 8; do
        [ "$_lock_attempts" -ne 0 ] || { echo "ABORT: could not acquire the nvdriver activation lock." >&2; exec 8<&-; return 1; }
        _lock_attempts=$((_lock_attempts - 1))
        [ "$nvdriver_lock_retry_delay" = 0 ] || sleep "$nvdriver_lock_retry_delay" || { exec 8<&-; return 1; }
    done
    if [ "${1:-}" != --recovery ]; then
        _pending_id=$(activation_identity "$nvdriver_activation_pending") || { exec 8<&-; return 1; }
        [ "$_pending_id" = - ] || { activation_pending_workspace loader >/dev/null || :; exec 8<&-; return 1; }
    fi
}

with_dma_retention_lock() (
    [ "$#" -gt 0 ] || return 1
    acquire_dma_retention_lock "" || return 1
    if ( "$@" ) 8<&-; then return 0; else return "$?"; fi
)

acquire_sudo_dma_retention_lock() {
    case "$#:${1:-}" in 0:|1:|1:--recovery) ;; *) echo "ABORT: invalid nvdriver lock arguments." >&2; return 1 ;; esac
    case "${activation_tools_dir:-}" in /*) ;; *) echo "ABORT: activation_tools_dir must be an absolute path." >&2; return 1 ;; esac
    _lock_helper=$activation_tools_dir/dma_retention_module.sh
    [ ! -L "$_lock_helper" ] && [ -f "$_lock_helper" ] || return 1
    sudo sh -c ':' || return 1
    lock_channels=$(mktemp -d -- "${TMPDIR:-/tmp}/nvdriver-lock.XXXXXX") || return 1
    if ! mkfifo -- "$lock_channels/hold" "$lock_channels/ready" || ! command exec 8<> "$lock_channels/hold"; then
        rm -rf -- "$lock_channels"; return 1
    fi
    (
        sudo -n sh -c '
            # Root resolves the helper physically and requires it, its directory, and every ancestor
            # to be root-owned and not group/other-writable (sticky root dirs allowed for ancestors),
            # then sources that resolved path.
            uid=$(id -u)
            [ -f "$1" ] && [ ! -L "$1" ] && helper=$(readlink -f -- "$1") && [ -f "$helper" ] || {
                echo "ABORT: $1 must be a regular root-owned file." >&2; exit 1
            }
            dir=$(dirname -- "$helper")
            for p in "$helper" "$dir"; do
                if [ -n "$(find "$p" -maxdepth 0 \( \( ! -user 0 -a ! -user "$uid" \) -o -perm -020 -o -perm -002 \) -print)" ]; then
                    echo "ABORT: $p must be root-owned and not group- or other-writable." >&2; exit 1
                fi
            done
            anc=$(dirname -- "$dir")
            while :; do
                if [ -n "$(find "$anc" -maxdepth 0 \( \( ! -user 0 -a ! -user "$uid" \) -o \( \( -perm -020 -o -perm -002 \) -a ! -perm -1000 \) \) -print)" ]; then
                    echo "ABORT: $anc must be root-owned and not group- or other-writable." >&2; exit 1
                fi
                [ "$anc" != / ] || break
                anc=$(dirname -- "$anc")
            done
            . "$helper"
            acquire_dma_retention_lock "$2" || exit 1
            printf "locked\n"
            cat >/dev/null
        ' sh "$_lock_helper" "${1:-}"
    ) < "$lock_channels/hold" > "$lock_channels/ready" 8>&- &
    lock_holder_pid=$!
    if ! command exec 9< "$lock_channels/ready"; then
        rm -rf -- "$lock_channels"
        kill "$lock_holder_pid" 2>/dev/null || :
        release_sudo_dma_retention_lock || :; return 1
    fi
    rm -rf -- "$lock_channels"
    if IFS= read -r lock_ready <&9 && [ "$lock_ready" = locked ]; then
        command exec 9<&-; return 0
    fi
    command exec 9<&-
    release_sudo_dma_retention_lock || :; return 1
}

release_sudo_dma_retention_lock() {
    command exec 8>&-
    if [ -n "${lock_holder_pid:-}" ]; then
        _lock_wait_rc=0; wait "$lock_holder_pid" || _lock_wait_rc=$?
        lock_holder_pid=''; return "$_lock_wait_rc"
    fi
}

exchange_module_directories() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    source=$1 destination=$2; shift 2
    "$@" python3 - "$source" "$destination" <<'PYTHON'
import ctypes, os, stat, sys
source, destination = map(os.fsencode, sys.argv[1:])
if not stat.S_ISDIR(os.lstat(source).st_mode):
    raise NotADirectoryError(source)
if os.path.lexists(destination):
    if not stat.S_ISDIR(os.lstat(destination).st_mode):
        raise NotADirectoryError(destination)
    libc = ctypes.CDLL(None, use_errno=True)
    libc.renameat2.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    libc.renameat2.restype = ctypes.c_int
    if libc.renameat2(-100, source, -100, destination, 2) != 0:
        err = ctypes.get_errno()
        raise OSError(err, f"could not exchange installed module directories: {os.strerror(err)}")
else:
    os.rename(source, destination)
PYTHON
)

copy_module_image() (
    [ "$#" -eq 2 ] && [ -f "$1" ] && [ -n "$2" ] && [ ! -d "$2" ] || return 1
    [ ! -e "$2" ] || [ "$(stat -L -c '%d:%i' -- "$1")" != "$(stat -L -c '%d:%i' -- "$2")" ] || return 1
    tmp=$(mktemp -- "$(dirname -- "$2")/.copy_module_image.XXXXXX") || return 1
    trap 'rm -f -- "$tmp"' EXIT
    case "$1" in
        *.ko.gz)  gzip -dc -- "$1" > "$tmp" || return 1 ;;
        *.ko.xz)  xz -dc -- "$1" > "$tmp" || return 1 ;;
        *.ko.zst) zstd -dc -- "$1" > "$tmp" || return 1 ;;
        *)        cp -f -- "$1" "$tmp" || return 1 ;;
    esac
    chmod 0644 -- "$tmp" && mv -fT -- "$tmp" "$2"
)

module_matches_build_id() (
    [ "$#" -eq 2 ] && [ -f "$1" ] && [ -r "$1" ] && [ -r "$2" ] && [ ! -d "$2" ] || return 2
    work=$(mktemp -d) || return 2
    trap 'rm -rf -- "$work"' EXIT
    module=$1
    case "$module" in
        *.ko.gz|*.ko.xz|*.ko.zst) copy_module_image "$module" "$work/module.ko" || return 2; module=$work/module.ko ;;
    esac
    objcopy --only-section=.note.gnu.build-id -O binary -- "$module" "$work/note" || return 2
    [ -s "$work/note" ] || return 2
    cmp -s -- "$work/note" "$2"
)

_is_valid_module_name() { case "${1:-}" in ''|.|..|*[!_[:alnum:].-]*) return 1 ;; esac; }

running_module_matches_build() {
    [ "$#" -eq 2 ] && [ -n "$2" ] && _is_valid_module_name "$1" || return 2
    require_loaded_module_build_id "$1" || return 2
    module_matches_build_id "$2" "$nvdriver_sysfs_module_root/$1/notes/.note.gnu.build-id"
}

dma_retention_pair_member() (
    [ "$#" -eq 2 ] && [ -n "$1" ] && [ -d "$1" ] && _is_valid_module_name "$2" || return 1
    dir=$1 name=$2
    case "$dir" in /*) ;; *) dir=./$dir ;; esac
    module=$(find -H "$dir" -mindepth 1 -maxdepth 1 \
        \( -name "$name.ko" -o -name "$name.ko.gz" -o -name "$name.ko.xz" -o -name "$name.ko.zst" \) -print) || return 1
    case "$module" in ''|*'
'*) echo "Expected one installed $name module in $dir." >&2; return 1 ;; esac
    [ ! -L "$module" ] && [ -f "$module" ] || { echo "Expected one installed $name module in $dir." >&2; return 1; }
    printf '%s\n' "$module"
)

dma_retention_pair_hashes() (
    [ "$#" -ge 1 ] && [ "$#" -le 3 ] && [ -n "$1" ] || exit 1
    dir=$1 core=${2:-nvidia_rs.ko} retention=${3:-nvidia_rs_dma_retention.ko}
    case "$dir" in /*) ;; *) dir=./$dir ;; esac
    CDPATH='' cd -P -- "$dir" || exit 1
    for f in "$core" "$retention"; do
        case "$f" in ''|.|..|*/*) exit 1 ;; esac
        [ ! -L "$f" ] && [ -f "$f" ] || exit 1
    done
    sha256sum -- "$core" "$retention"
)

record_dma_retention_install() (
    [ "$#" -ge 1 ] && [ -n "$1" ] || return 1
    entry_dir=$1; shift
    "$@" install -D -T -m 0644 -- /dev/null "$entry_dir/dma-retention-install.paired"
)

insmod_with_supported_nvdriver_args() (
    [ "$#" -ge 1 ] && [ -n "$1" ] || return 1
    module=$1; shift
    if [ "$#" -eq 0 ]; then insmod "$module"; return; fi
    parameters=$(modinfo -p -- "$module") || return 1
    compat=0
    if printf '%s\n' "$parameters" | tr '-' '_' | grep -q '^uvm_sysfs_compat:'; then compat=1; fi
    for arg do
        shift
        arg_name=$(printf '%s\n' "${arg%%=*}" | tr '-' '_')
        [ "$arg_name" != uvm_sysfs_compat ] || [ "$compat" = 1 ] || continue
        case "$arg" in
            *=\"*\") ;;
            *=*[[:space:]]*) arg="${arg%%=*}=\"${arg#*=}\"" ;;
        esac
        set -- "$@" "$arg"
    done
    insmod "$module" "$@"
)

restore_saved_module() {
    [ "$#" -ge 3 ] && [ "$#" -le 4 ] && [ -n "$1" ] && [ -d "$1" ] && _is_valid_module_name "$2" &&
        [ ! -L "$1/$2.ko" ] && [ -f "$1/$2.ko" ] || return 1
    with_saved_module_parameters "$1" "$3" "${4:-}" insmod_with_supported_nvdriver_args "$1/$2.ko"
}

stage_dma_retention_pair() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] && [ -d "$1" ] && [ -d "$2" ] || return 1
    source=$1 dest=$2; shift 2
    [ "$(stat -L -c '%d:%i' -- "$source")" != "$(stat -L -c '%d:%i' -- "$dest")" ] || return 1
    tmp=''
    trap '[ -z "$tmp" ] || "$@" rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    hashes=$(dma_retention_pair_hashes "$source") || return 1
    record_dma_retention_install "$dest" "$@" || return 1
    for f in nvidia_rs.ko nvidia_rs_dma_retention.ko; do
        tmp=$dest/.$f.$$
        "$@" rm -f -- "$tmp" && "$@" install -m 0644 -T -- "$source/$f" "$tmp" &&
            "$@" mv -fT -- "$tmp" "$dest/$f" || return 1
        tmp=''
    done
    installed_hashes=$(dma_retention_pair_hashes "$dest") || return 1
    if [ "$hashes" != "$installed_hashes" ]; then
        echo "ABORT: installed modules in $dest differ from the source pair in $source." >&2; return 1
    fi
    tmp=$dest/.dma-retention-pair.sha256.$$
    "$@" rm -f -- "$tmp" && printf '%s\n' "$hashes" | "$@" tee -- "$tmp" >/dev/null &&
        "$@" chmod 0644 -- "$tmp" && "$@" mv -fT -- "$tmp" "$dest/dma-retention-pair.sha256" || return 1
    tmp=''
)

stage_nvdriver_companions() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -d "$1" ] || return 1
    dest=$1; shift
    nl='
'
    seen=$nl
    for file do
        base=${file##*/}
        case "$base" in ''|.|..|*"$nl"*) return 1 ;; esac
        case "$seen" in *"$nl$base$nl"*) return 1 ;; esac
        seen="$seen$base$nl"
        [ ! -L "$file" ] && [ -f "$file" ] && [ ! -d "$dest/$base" ] || return 1
    done
    tmp=''
    trap '[ -z "$tmp" ] || rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    for file do
        base=${file##*/}
        tmp=$(mktemp -- "$dest/.stage_companion.XXXXXX") || return 1
        install -m 0644 -T -- "$file" "$tmp" && cmp -s -- "$file" "$tmp" && mv -fT -- "$tmp" "$dest/$base" || return 1
        tmp=''
    done
)

verify_dma_retention_pair() (
    if [ "$#" -ge 1 ] && [ "$#" -le 3 ] && [ -n "$1" ] && [ -d "$1" ] &&
        [ ! -L "$1/dma-retention-pair.sha256" ] && [ -f "$1/dma-retention-pair.sha256" ] &&
        hashes=$(dma_retention_pair_hashes "$@") &&
        printf '%s\n' "$hashes" | cmp -s -- "$1/dma-retention-pair.sha256" -; then
        return 0
    fi
    echo "ABORT: nvidia_rs and nvidia_rs_dma_retention do not match the staged pair in ${1:-}; restage both modules." >&2
    return 1
)

copy_verified_dma_retention_pair() (
    [ "$#" -ge 2 ] && [ "$#" -le 4 ] && [ -n "$1" ] && [ -n "$2" ] && [ -d "$1" ] && [ -d "$2" ] || return 1
    source=$1 dest=$2 module=${3:-nvidia_rs.ko} retention=${4:-nvidia_rs_dma_retention.ko}
    for f in "$module" "$retention"; do case "$f" in ''|.|..|*/*) return 1 ;; esac; done
    [ ! -L "$source/dma-retention-pair.sha256" ] && [ -f "$source/dma-retention-pair.sha256" ] || return 1
    verify_dma_retention_pair "$source" "$module" "$retention" || return 1
    for f in "$module" "$retention" dma-retention-pair.sha256; do
        [ ! -d "$dest/$f" ] || return 1
        [ ! -e "$dest/$f" ] || [ "$(stat -L -c '%d:%i' -- "$source/$f")" != "$(stat -L -c '%d:%i' -- "$dest/$f")" ] || return 1
    done
    tmp=''
    trap '[ -z "$tmp" ] || rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    for f in "$module" "$retention" dma-retention-pair.sha256; do
        tmp=$(mktemp -- "$dest/.copy_pair.XXXXXX") || return 1
        cp -f -- "$source/$f" "$tmp" && chmod 0644 -- "$tmp" && mv -fT -- "$tmp" "$dest/$f" || return 1
        tmp=''
    done
    verify_dma_retention_pair "$dest" "$module" "$retention"
)

remove_introduced_retention() {
    if [ "$#" -ne 1 ] || [ -z "$1" ] || ! running_module_matches_build nvidia_rs_dma_retention "$1"; then
        echo "ABORT: loaded DMA retention module does not match the replacement image." >&2; return 1
    fi
    if ! retention_has_refcount 0; then
        echo "ABORT: cannot remove DMA retention without a zero reference count." >&2; return 1
    fi
    rmmod nvidia_rs_dma_retention
}

prepare_dma_retention() (
    [ "$#" -ge 2 ] || return 1
    mode=$1 staged=$2; shift 2
    policy=$(configured_retention_policy "$@") || return
    prepare_dma_retention_with_policy "$mode" "$staged" ${policy:+"$policy"}
)

prepare_dma_retention_with_policy() (
    [ "$#" -ge 2 ] || return 1
    mode=$1 staged=$2; shift 2
    case "$mode" in load|restore|preflight|preserve|dependency) ;; *) return 1 ;; esac
    if [ -L "$staged" ] || [ ! -f "$staged" ] || [ ! -r "$staged" ]; then
        echo "ABORT: cannot read staged nvidia_rs_dma_retention module $staged." >&2; return 1
    fi
    sysfs=$nvdriver_sysfs_module_root/nvidia_rs_dma_retention
    if [ -d "$sysfs" ]; then
        match_rc=0; running_module_matches_build nvidia_rs_dma_retention "$staged" || match_rc=$?
        if [ "$match_rc" -eq 0 ]; then
            case "$mode" in preflight|dependency) return 0 ;; esac
            apply_retention_policy "$@"; return
        elif [ "$match_rc" -ne 1 ]; then
            echo "ABORT: could not compare loaded nvidia_rs_dma_retention build ID with $staged." >&2; return 1
        fi
        replaceable_refs=0
        if [ "$mode" = preflight ] && [ -e "$sysfs/holders/nvidia_rs" ]; then replaceable_refs=1; fi
        refcount_status=0; retention_has_refcount "$replaceable_refs" || refcount_status=$?
        if [ "$refcount_status" -eq 2 ]; then
            if [ "$mode" = preflight ]; then
                echo "Activation of nvidia_rs.ko and nvidia_rs_dma_retention.ko is deferred. nvidia_rs_dma_retention is pinned." >&2
            else
                echo "ABORT: nvidia_rs_dma_retention is pinned and cannot be replaced." >&2
            fi
            return 2
        fi
        [ "$refcount_status" -eq 0 ] || return 1
        if [ "$mode" = preserve ] || [ "$mode" = dependency ]; then
            echo "ABORT: use tools/dev_reload.sh to replace the loaded DMA retention module with rollback." >&2; return 1
        fi
        if [ "$mode" = preflight ]; then return 0; fi
        rmmod nvidia_rs_dma_retention || return 1
    fi
    if [ "$mode" != preflight ]; then insmod_with_supported_nvdriver_args "$staged" "$@"; fi
)

activation_loader() (
    loader=${activation_tools_dir:-tools}/load_nvdriver_module.sh
    [ ! -L "$loader" ] && [ -f "$loader" ] || return 1
    activation_root sh -- "$loader" --locked "$@"
)

activation_verify_kmod_softdeps() (
    while read -r type pattern _rest || [ -n "$type" ]; do
        [ "$type" = softdep ] && [ -n "$pattern" ] || continue
        norm=$pattern
        case "$norm" in
            *-*) norm=$(printf '%s\n' "$norm" | awk '{o="";b=0;for(i=1;i<=length($0);i++){c=substr($0,i,1);if(c=="[")b=1;else if(c=="]")b=0;else if(c=="-"&&!b)c="_";o=o c}print o}') || return 1 ;;
        esac
        for module in nvidia_rs nvidia_rs_dma_retention; do
            # shellcheck disable=SC2254
            case "$module" in
                $norm) echo "ABORT: the managed loader cannot honor modprobe soft dependencies for $module ($pattern)." >&2; return 1 ;;
            esac
        done
    done
)

_same_regular_file() (
    [ -f "$1" ] && [ -f "$2" ] && id1=$(stat -L -c '%d:%i' -- "$1") && id2=$(stat -L -c '%d:%i' -- "$2") && [ "$id1" = "$id2" ]
)

activation_verify_kmod_selection() (
    [ "$#" -eq 1 ] && [ -n "$1" ] && [ -d "$1" ] || return 1
    config=$(activation_modprobe_config) || return
    activation_verify_kmod_softdeps <<CONFIG || return
$config
CONFIG
    for member in nvidia_rs nvidia_rs_dma_retention; do
        expected=$(dma_retention_pair_member "$1" "$member") || return
        selected=$(modinfo -n -- "$member") || return
        if ! _same_regular_file "$expected" "$selected"; then
            echo "ABORT: kmod selects $selected instead of $expected." >&2; return 1
        fi
    done
    plan=$(modprobe --show-depends nvidia_rs) || return
    seen_core=0 seen_retention=0
    while read -r action path _rest; do
        [ "$action" = insmod ] || continue
        case "${path##*/}" in
            nvidia_rs.ko|nvidia_rs.ko.*) member=nvidia_rs; seen_core=1 ;;
            nvidia_rs_dma_retention.ko|nvidia_rs_dma_retention.ko.*) member=nvidia_rs_dma_retention; seen_retention=1 ;;
            *) continue ;;
        esac
        expected=$(dma_retention_pair_member "$1" "$member") || return
        if ! _same_regular_file "$expected" "$path"; then
            echo "ABORT: kmod plans to insert $path instead of $expected." >&2; return 1
        fi
    done <<PLAN
$plan
PLAN
    if [ "$seen_core" -ne 1 ]; then echo "ABORT: kmod does not plan to insert nvidia_rs." >&2; return 1; fi
    if [ "$seen_retention" -ne 1 ]; then echo "ABORT: kmod does not plan to insert nvidia_rs_dma_retention." >&2; return 1; fi
)

save_matching_module_image() (
    [ "$#" -ge 3 ] && _is_valid_module_name "$1" && [ -f "$2" ] && [ -r "$2" ] && [ -n "$3" ] && [ ! -d "$3" ] || return 1
    name=$1 note=$2 destination=$3; shift 3
    installed=$(modinfo -n -- "$name" 2>/dev/null) || installed=''
    tmp=$(mktemp -- "$(dirname -- "$destination")/.save_match.XXXXXX") || return 1
    trap '[ -z "$tmp" ] || rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    for module in "$installed" "$@"; do
        [ -n "$module" ] && [ -f "$module" ] && [ -r "$module" ] || continue
        copy_module_image "$module" "$tmp" || continue
        if module_matches_build_id "$tmp" "$note"; then
            mv -fT -- "$tmp" "$destination" || return 1
            tmp=''; return 0
        fi
    done
    echo "ABORT: No on-disk $name module matches the loaded build ID." >&2; return 1
)

save_retention_image() (
    [ "$#" -ge 3 ] && [ "$#" -le 4 ] && [ -d "$1" ] && [ -n "$2" ] && [ -d "$3" ] || return 1
    snap_dir=$(activation_snapshot_root "$1") || return 1
    save_matching_module_image nvidia_rs_dma_retention "$3/retention-build-id" "$3/nvidia_rs_dma_retention.ko" \
        "$snap_dir/nvidia_rs_dma_retention.ko" "$1/nvidia_rs_dma_retention.ko" "$2/nvidia_rs_dma_retention.ko" \
        "$2/nvidia_rs_dma_retention.ko.gz" "$2/nvidia_rs_dma_retention.ko.xz" "$2/nvidia_rs_dma_retention.ko.zst" \
        "kernel-open/nvidia_rs_dma_retention.ko" ${4:+"$4"}
)

save_loaded_retention() (
    [ "$#" -ge 3 ] && [ "$#" -le 4 ] && [ -d "$3" ] || return 1
    retention=$nvdriver_sysfs_module_root/nvidia_rs_dma_retention
    if [ -d "$retention" ]; then
        require_loaded_module_build_id nvidia_rs_dma_retention || return 1
        rm -f -- "$3/no-retention" || return 1
        copy_module_image "$retention/notes/.note.gnu.build-id" "$3/retention-build-id" || return 1
        save_retention_image "$@" || return 1
        [ ! -L "$3/retention-parameters" ] && mkdir -p -- "$3/retention-parameters" || return 1
        save_module_parameters nvidia_rs_dma_retention "$3/retention-parameters"
    else
        install -m 0644 -T -- /dev/null "$3/no-retention"
    fi
)

restore_saved_retention() (
    [ "$#" -eq 2 ] && [ -d "$1" ] || return 1
    case "$2" in 0|1) ;; *) return 1 ;; esac
    dir=$1 replace=$2; snap=$(activation_snapshot_root "$dir") || return 1
    sysfs=$nvdriver_sysfs_module_root/nvidia_rs_dma_retention
    [ ! -L "$snap/no-retention" ] || return 1
    if [ -f "$snap/no-retention" ]; then
        [ -d "$sysfs" ] || return 0
        [ "$replace" = 1 ] || return 1
        remove_introduced_retention "$dir/replacement/nvidia_rs_dma_retention.ko"; return
    fi
    [ ! -L "$snap/retention-build-id" ] && [ -f "$snap/retention-build-id" ] && [ -s "$snap/retention-build-id" ] || return 1
    if [ -d "$sysfs" ] && [ -r "$sysfs/notes/.note.gnu.build-id" ] &&
        cmp -s -- "$snap/retention-build-id" "$sysfs/notes/.note.gnu.build-id"; then
        [ "$replace" != 1 ] || with_saved_module_parameters "$snap/retention-parameters" "" "" apply_retention_policy || return
    else
        [ "$replace" = 1 ] || return 1
        retention=$snap/nvidia_rs_dma_retention.ko
        [ ! -L "$retention" ] && [ -f "$retention" ] &&
            module_matches_build_id "$retention" "$snap/retention-build-id" || return 1
        with_saved_module_parameters "$snap/retention-parameters" "" "" \
            prepare_dma_retention_with_policy restore "$retention" || return
        [ -d "$sysfs" ] && [ -r "$sysfs/notes/.note.gnu.build-id" ] &&
            cmp -s -- "$snap/retention-build-id" "$sysfs/notes/.note.gnu.build-id" || return 1
    fi
    saved_module_parameters_match "$snap/retention-parameters" nvidia_rs_dma_retention || {
        echo "ABORT: the loaded DMA retention policy differs from the snapshot." >&2; return 1
    }
)

verify_retention_rollback_snapshot() (
    if [ "$#" -eq 1 ] && [ -d "$1" ] && snap=$(activation_snapshot_root "$1") &&
        restore_saved_retention "$1" 0 &&
        { { [ ! -L "$snap/no-retention" ] && [ -f "$snap/no-retention" ]; } ||
            { [ ! -L "$snap/nvidia_rs_dma_retention.ko" ] && [ -f "$snap/nvidia_rs_dma_retention.ko" ] &&
                module_matches_build_id "$snap/nvidia_rs_dma_retention.ko" "$snap/retention-build-id"; }; }; then
        return 0
    fi
    echo "ABORT: cannot verify the saved DMA retention state and rollback image." >&2; return 1
)

restore_saved_desktop_modules() (
    [ "$#" -eq 1 ] && [ -d "$1" ] || return 1
    snap=$(activation_snapshot_root "$1") || return 1
    modules=$(nvdriver_companion_modules) || return 1
    while IFS= read -r name; do
        [ -n "$name" ] && [ -d "$snap/$name" ] && [ ! -d "$nvdriver_sysfs_module_root/$name" ] || continue
        restore_saved_module "$snap/$name" "$name" "" || {
            echo "ABORT: rollback incomplete; could not restore $name." >&2; return 1
        }
    done <<MODULES
$modules
MODULES
)

activation_snapshot_pair() (
    [ "$#" -ge 3 ] && [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] || return 1
    dir=$1 pair_dir=$2 retention_candidate=$3; shift 3
    mkdir -p -- "$dir" && chmod 0700 -- "$dir" || return 1
    snap_dir=$(activation_snapshot_root "$dir") || return 1
    prev_gen=''
    if [ -L "$dir/current" ]; then prev_gen=$(readlink -- "$dir/current") || prev_gen=''; fi
    work=''; link_tmp=''
    trap 'if [ -n "$work" ]; then [ "$(readlink -- "$dir/current" 2>/dev/null || :)" = "$(basename -- "$work")" ] || rm -rf -- "$work" >/dev/null 2>&1 || :; fi; [ -z "$link_tmp" ] || rm -f -- "$link_tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    work=$(mktemp -d -- "$dir/snapshot.XXXXXX") || return 1
    link_tmp=$(mktemp -u -- "$dir/.current.tmp.XXXXXX") || return 1

    core=$nvdriver_sysfs_module_root/nvidia_rs
    instance=$(activation_identity "$core") || return 1
    if [ -d "$core" ]; then
        require_loaded_module_build_id nvidia_rs || return 1
        cp -- "$core/notes/.note.gnu.build-id" "$work/core-build-id" || return 1
        save_matching_module_image nvidia_rs "$work/core-build-id" "$work/nvidia_rs.ko" \
            "$snap_dir/nvidia_rs.ko" "$dir/nvidia_rs.ko" "$@" || return 1
        save_module_parameters nvidia_rs "$work" || return 1
    else
        install -m 0644 -T -- /dev/null "$work/no-core" || return 1
    fi
    save_loaded_retention "$dir" "$pair_dir" "$work" "$retention_candidate" || return 1

    candidate_dir=$(dirname -- "$retention_candidate") || return 1
    for name in $(nvdriver_companion_modules); do
        [ -d "$nvdriver_sysfs_module_root/$name" ] || continue
        mkdir -- "$work/$name" || return 1
        require_loaded_module_build_id "$name" || return 1
        save_matching_module_image "$name" "$nvdriver_sysfs_module_root/$name/notes/.note.gnu.build-id" \
            "$work/$name/$name.ko" "$snap_dir/$name/$name.ko" "$dir/$name/$name.ko" "$pair_dir/$name.ko" \
            "$pair_dir/$name.ko.gz" "$pair_dir/$name.ko.xz" "$pair_dir/$name.ko.zst" \
            "$candidate_dir/$name.ko" || return 1
        save_module_parameters "$name" "$work/$name" || return 1
    done
    current_instance=$(activation_identity "$core") || return 1
    if [ "$current_instance" != "$instance" ]; then
        echo "ABORT: the loaded core changed during the activation snapshot." >&2; return 1
    fi
    printf '%s\n' "$instance" > "$work/core-instance" || return 1
    gen_name=$(basename -- "$work") || return 1
    ln -s -- "$gen_name" "$link_tmp" || return 1
    mv -fT -- "$link_tmp" "$dir/current" || return 1
    work=''; link_tmp=''
    case "$prev_gen" in snapshot.*) case "$prev_gen" in */*|"$gen_name") ;; *) rm -rf -- "${dir:?}/$prev_gen" ;; esac ;; esac
    for stale in "$dir"/snapshot.*; do
        [ -d "$stale" ] || continue
        [ "$(basename -- "$stale")" = "$gen_name" ] || rm -rf -- "$stale"
    done
    rm -rf -- "$dir"/parameter.* "$dir/core-build-id" "$dir/core-instance" "$dir/nvidia_rs.ko" \
        "$dir/retention-build-id" "$dir/nvidia_rs_dma_retention.ko" "$dir/no-core" "$dir/no-retention" \
        "$dir/retention-parameters"
    for name in $(nvdriver_companion_modules); do rm -rf -- "${dir:?}/$name"; done
)

activation_stock_module_order() { printf '%s\n' nvidia nvidia_uvm nvidia_modeset nvidia_drm; }

activation_snapshot_stock() (
    [ "${1:-0}" = 1 ] || return 0
    loaded=$(lsmod) || return
    for module in $(activation_stock_module_order); do
        if printf '%s\n' "$loaded" | grep -q "^$module "; then printf '%s\n' "$module"; fi
    done
)

activation_unload_stock() (
    [ -n "${stock_modules_snapshot:-}" ] || return 1
    modules=$(activation_root cat -- "$stock_modules_snapshot") || return
    set -f; set --
    for module in $modules; do
        case "$module" in
            nvidia|nvidia_uvm|nvidia_modeset|nvidia_drm) set -- "$module" "$@" ;;
            *) echo "ABORT: invalid stock module name $module." >&2; return 1 ;;
        esac
    done
    for module do
        activation_root rmmod "$module" || echo "WARN: stock $module could not be removed." >&2
    done
)

activation_restore_stock() (
    [ -n "${stock_modules_snapshot:-}" ] || return 1
    _snap_present=$(activation_root sh -c 'if [ -f "$1" ]; then printf y; else printf n; fi' _ "$stock_modules_snapshot") || return
    [ "$_snap_present" = y ] || return 0
    modules=$(activation_root cat -- "$stock_modules_snapshot") || return
    loaded=$(lsmod) || return
    status=0
    for module in $(activation_stock_module_order); do
        printf '%s\n' "$modules" | grep -Fxq -- "$module" || continue
        if printf '%s\n' "$loaded" | grep -q "^$module "; then continue; fi
        dependency=''
        case "$module" in
            nvidia_uvm|nvidia_modeset) dependency=nvidia ;;
            nvidia_drm) dependency=nvidia_modeset ;;
        esac
        if [ -n "$dependency" ] && ! printf '%s\n' "$loaded" | grep -q "^$dependency "; then
            echo "ABORT: recovery could not restore stock module $module without $dependency." >&2
            status=1; continue
        fi
        probe_status=0
        activation_root modprobe --ignore-install "$module" || probe_status=$?
        loaded=$(lsmod) || return
        if [ "$probe_status" -ne 0 ] || ! printf '%s\n' "$loaded" | grep -q "^$module "; then
            echo "ABORT: recovery could not restore stock module $module (modprobe status $probe_status)." >&2
            status=1
        fi
    done
    return "$status"
)

activation_binding_identity() { [ "$#" -eq 1 ] && [ -n "$1" ] && stat -Lc '%d:%i' -- "$1"; }

activation_verify_binding() (
    [ "$#" -ge 2 ] && [ "$#" -le 3 ] && [ -n "$1" ] && validate_retention_policy_value "$1" && [ -n "$2" ] || return 1
    bdf=$1 expected=$2 path=${3:-$nvdriver_sysfs_pci_root/devices/$1}
    if ! current=$(activation_binding_identity "$path" 2>/dev/null) || [ "$current" != "$expected" ]; then
        echo "ABORT: the PCI function at $bdf differs from the rollback snapshot." >&2
        return 1
    fi
)

activation_require_bound_binding() (
    [ "$#" -ge 1 ] && [ "$#" -le 2 ] && [ -n "$1" ] && validate_retention_policy_value "$1" || return 1
    bdf=$1 identity=${2:-} path=$nvdriver_sysfs_pci_root/drivers/nvidia_rs/$1
    if [ ! -e "$path" ]; then
        echo "ABORT: could not restore the nvidia_rs binding for $bdf; the driver did not bind the saved PCI function." >&2
        return 1
    fi
    [ -z "$identity" ] || activation_verify_binding "$bdf" "$identity" "$path"
)

activation_snapshot_bindings() (
    for device in "$nvdriver_sysfs_pci_root"/drivers/nvidia_rs/????:*:*.*; do
        [ -e "$device" ] || continue
        bdf=${device##*/}
        [ -n "$bdf" ] && validate_retention_policy_value "$bdf" || return 1
        identity=$(activation_binding_identity "$device") || return
        printf '%s %s\n' "$bdf" "$identity"
    done
)

activation_resolve_gpu_bindings() (
    script=${activation_tools_dir:-tools}/read_nvdriver_gpu_minors.py
    [ ! -L "$script" ] && [ -f "$script" ] || return 1
    activation_root timeout 5 python3 -- "$script"
)

activation_authorized_bindings() (
    [ "$#" -eq 2 ] || return 1
    allowed=$1 target=$2
    records=$(activation_snapshot_bindings) || return
    while read -r bdf _identity || [ -n "$bdf" ]; do
        [ -n "$bdf" ] || continue
        case ",$target," in
            ",*,"|*",$bdf,"*) ;;
            *) echo "ABORT: $bdf is outside the recorded replacement binding targets." >&2; return 1 ;;
        esac
        case ",$allowed," in
            *",$bdf,"*) ;;
            *) echo "Refusing rollback: rerun with NV_RS_DEV_RELOAD_BDF=$bdf for a single GPU, or authorize all replacement GPUs with NV_RS_DEV_RELOAD_RECOVERY_BDFS." >&2; return 1 ;;
        esac
    done <<RECORD
$records
RECORD
    [ -z "$records" ] || printf '%s\n' "$records"
)

activation_unbind_replacement() (
    [ "$#" -eq 2 ] && [ -n "$2" ] || return 1
    records=$1 unbind=$2
    while read -r bdf identity _extra || [ -n "$bdf" ]; do
        [ -n "$bdf" ] || continue
        [ -z "$_extra" ] || return 1
        activation_core_has_id "${activation_id:-}" || return
        activation_verify_binding "$bdf" "$identity" "$nvdriver_sysfs_pci_root/drivers/nvidia_rs/$bdf" || return
        "$unbind" "$bdf" || return
    done <<RECORD
$records
RECORD
)

activation_snapshot_aliases() (
    script=${activation_tools_dir:-tools}/bind_dev_nodes.sh
    [ ! -L "$script" ] && [ -f "$script" ] || return 1
    activation_root bash -- "$script" --list-bound
)

activation_bind_aliases() (
    case "${1:-}" in --bind|--unbind) mode=$1 ;; *) return 1 ;; esac
    script=${activation_tools_dir:-tools}/bind_dev_nodes.sh
    [ ! -L "$script" ] && [ -f "$script" ] || return 1
    shift
    [ "$#" -gt 0 ] || return 0
    for alias in "$@"; do
        case "$alias" in
            nvidiactl|nvidia-uvm|nvidia-modeset|nvidia0) ;;
            nvidia[1-9]*)
                case "${alias#nvidia}" in *[!0-9]*) echo "ABORT: invalid device alias $alias." >&2; return 1 ;; esac ;;
            *) echo "ABORT: invalid device alias $alias." >&2; return 1 ;;
        esac
    done
    activation_root bash -- "$script" "$mode" --only "$@"
)

activation_unbind_current_aliases() (
    aliases=$(activation_snapshot_aliases) || return
    set -f; set --
    for alias in $aliases; do set -- "$@" "$alias"; done
    activation_bind_aliases --unbind "$@"
)

activation_restore_alias_snapshot() (
    [ -n "${alias_snapshot:-}" ] || return 1
    native_alias=${1:-}
    aliases=$(activation_root cat -- "$alias_snapshot") || return
    set -f; set --
    for alias in $aliases; do
        [ "$alias" = "$native_alias" ] || set -- "$@" "$alias"
    done
    activation_bind_aliases --bind "$@"
)

_activation_path_kind() {
    [ "$#" -eq 1 ] && [ -n "$1" ] &&
        activation_root sh -c 'if [ ! -L "$1" ] && [ -d "$1" ]; then printf d; elif [ -f "$1" ]; then printf f; elif [ -e "$1" ] || [ -L "$1" ]; then printf e; else printf n; fi' _ "$1"
}

activation_refresh_dependencies() (
    [ -n "${activation_kernel_release:-}" ] || return 0
    case "$activation_kernel_release" in -*|*[[:space:]]*) return 1 ;; esac
    activation_root depmod -a -- "$activation_kernel_release"
)

activation_publish_files() (
    [ "${stage_dir:-}" != - ] || return 0
    [ -n "${stage_dir:-}" ] && [ -n "${INSTALL_DIR:-}" ] || return 1
    exchange_module_directories "$stage_dir" "$INSTALL_DIR" activation_root || return
    activation_refresh_dependencies
)

activation_restore_files() (
    [ "${stage_dir:-}" != - ] || return 0
    [ -n "${stage_dir:-}" ] && [ -n "${INSTALL_DIR:-}" ] && [ -n "${dependency_restore_pending:-}" ] || return 1
    live_identity=$(activation_identity "$INSTALL_DIR") || return
    displaced_identity=$(activation_identity "$stage_dir") || return
    if [ "$live_identity" = "${staged_identity:-}" ] && [ "$displaced_identity" = "${previous_identity:-}" ]; then
        activation_root install -m 0644 -T -- /dev/null "$dependency_restore_pending" || return
        exchange_module_directories "$INSTALL_DIR" "$stage_dir" activation_root || {
            echo "ABORT: could not restore the previous installation at $stage_dir." >&2; return 1
        }
    elif [ "$live_identity" != "${previous_identity:-}" ] || [ "$displaced_identity" != "${staged_identity:-}" ]; then
        echo "ABORT: cannot identify the previous and staged installations at $INSTALL_DIR and $stage_dir." >&2
        return 1
    else
        pending=$(_activation_path_kind "$dependency_restore_pending") || return
        [ "$pending" != n ] || return 0
    fi
    if ! activation_refresh_dependencies; then
        echo "ABORT: could not refresh module dependencies after rollback. Preserving $stage_dir." >&2
        return 1
    fi
)

activation_commit() {
    [ -n "${activation_pending:-}" ] || return 1
    if [ "$#" -gt 0 ]; then "$@" || return; fi
    activation_root rm -f -- "$activation_pending"
}

_activation_readlink_line() {
    _rl=$(activation_root readlink "$1" -- "$2" && printf '.') || return
    _rl=${_rl%.}; _rl=${_rl%'
'}
    case "$_rl" in
        /*) case "$_rl" in *'
'*) return 1 ;; esac ;;
        *) return 1 ;;
    esac
    printf '%s\n' "$_rl"
}

activation_save_configuration() (
    [ "$#" -eq 1 ] && [ -n "${configuration_snapshot:-}" ] || return 1
    case "$1" in
        /*) case "$1" in *'
'*) return 1 ;; esac ;;
        *) return 1 ;;
    esac
    base=$(basename -- "$1") || return 1
    case "$base" in ''|/|.|..) return 1 ;; esac
    parent=$(_activation_readlink_line -m "$(dirname -- "$1")") || return
    case "$parent" in /) path=/$base ;; /*) path=$parent/$base ;; *) return 1 ;; esac
    activation_root install -d -m 0700 -- "$configuration_snapshot" || return
    saved=''
    paths_kind=$(_activation_path_kind "$configuration_snapshot/paths") || return
    if [ "$paths_kind" = f ]; then
        saved=$(activation_root cat -- "$configuration_snapshot/paths") || return
        if printf '%s\n' "$saved" | grep -Fxq -- "$path"; then return 0; fi
    fi
    path_kind=$(_activation_path_kind "$path") || return
    [ "$path_kind" != d ] || return 1
    if [ "$path_kind" != n ]; then
        activation_root cp -a --parents -- "$path" "$configuration_snapshot" || return
    fi
    tmp=''
    trap '[ -z "$tmp" ] || activation_root rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    tmp=$(activation_root mktemp -- "$configuration_snapshot/.paths.XXXXXX") || return
    { [ -z "$saved" ] || printf '%s\n' "$saved"; printf '%s\n' "$path"; } |
        activation_root tee -- "$tmp" >/dev/null &&
        activation_root chmod 0600 -- "$tmp" &&
        activation_root mv -fT -- "$tmp" "$configuration_snapshot/paths" || return
    tmp=''
)

activation_write_configuration() (
    [ "$#" -eq 1 ] && [ -n "$1" ] || return 1
    target=$(_activation_readlink_line -f "$1") || return
    activation_save_configuration "$target" || return
    activation_root tee -- "$target" >/dev/null
)

activation_install_configuration() (
    [ "$#" -eq 3 ] && [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] || return 1
    activation_save_configuration "$3" || return
    activation_root install -m "$1" -T -- "$2" "$3"
)

activation_restore_configuration() (
    [ -n "${configuration_snapshot:-}" ] || return 1
    paths_kind=$(_activation_path_kind "$configuration_snapshot/paths") || return
    [ "$paths_kind" = f ] || return 0
    paths=$(activation_root cat -- "$configuration_snapshot/paths") || return
    reload_systemd=0 restore_rc=0
    while IFS= read -r path || [ -n "$path" ]; do
        [ -n "$path" ] || continue
        case "$path" in /*) ;; *) restore_rc=1; break ;; esac
        case "$path" in
            /etc/systemd/system/*|/run/systemd/system/*|/usr/lib/systemd/system/*) reload_systemd=1 ;;
        esac
        saved_kind=$(_activation_path_kind "$configuration_snapshot$path") || { restore_rc=$?; break; }
        if [ "$saved_kind" != n ]; then
            activation_root cp -a --remove-destination -- "$configuration_snapshot$path" "$path" || { restore_rc=$?; break; }
        else
            activation_root rm -f -- "$path" || { restore_rc=$?; break; }
        fi
    done <<RECORD
$paths
RECORD
    if [ "$reload_systemd" -eq 1 ]; then
        activation_root systemctl daemon-reload || [ "$restore_rc" -ne 0 ] || restore_rc=$?
    fi
    return "$restore_rc"
)

_activation_write_atomic() (
    [ "$#" -eq 2 ] && [ -n "$1" ] || return 1
    tmp=''
    trap '[ -z "$tmp" ] || activation_root rm -f -- "$tmp" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    tmp=$(activation_root mktemp -- "$(dirname -- "$1")/.tmp.XXXXXX") || return
    printf '%s\n' "$2" | activation_root tee -- "$tmp" >/dev/null &&
        activation_root chmod 0600 -- "$tmp" && activation_root mv -fT -- "$tmp" "$1" || return
    tmp=''
)

activation_remove_replacement() {
    [ "$#" -gt 0 ] && [ -n "$1" ] || return 1
    _id_rc=0; activation_core_has_id "${activation_id:-}" || _id_rc=$?
    if [ "$_id_rc" -ne 0 ]; then
        if [ "$_id_rc" -eq 1 ]; then
            echo "ABORT: the loaded nvidia_rs core was not activated by this ${activation_label:-install}; unload it, then retry." >&2
            if [ -n "${legacy_restore_pending:-}" ]; then
                _leg=$(_activation_path_kind "$legacy_restore_pending") || return
                [ "$_leg" != f ] || echo "A legacy core restore was in progress. See interrupted rollback in docs/INSTALL.md." >&2
            fi
        fi
        return "$_id_rc"
    fi
    "$@"
}

activation_previous_core_is_loaded() (
    [ -n "${restore_dir:-}" ] || return 1
    snap_dir=$(activation_snapshot_root "$restore_dir") || return
    core=$nvdriver_sysfs_module_root/nvidia_rs
    activation_root cmp -s -- "$snap_dir/core-build-id" "$core/notes/.note.gnu.build-id" || return
    instance=$(activation_identity "$core") || return
    override='' target='' id_rc=0
    activation_core_has_id "${restore_activation_id:-}" || id_rc=$?
    if [ "$id_rc" -eq 0 ]; then
        override="activation_id=$restore_activation_id"; target=${activation_restore_target:-}
    elif [ "$id_rc" -ne 1 ]; then
        return "$id_rc"
    else
        leg=n
        [ -z "${legacy_restore_pending:-}" ] || leg=$(_activation_path_kind "$legacy_restore_pending") || return
        if [ "$instance" != "${previous_core_instance:-}" ] || [ "$leg" = f ]; then
            [ -n "${restored_core_snapshot:-}" ] && rs_kind=$(_activation_path_kind "$restored_core_snapshot") || return
            [ "$rs_kind" = f ] && activation_root grep -Fxq -- "$instance" "$restored_core_snapshot" || return
            target=${activation_restore_target:-}
        fi
    fi
    activation_loader --check-saved-core-options "$restore_dir" "$override" "$target"
)

activation_record_replacement() (
    [ "$#" -eq 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    saved=$1/replacement/nvidia_rs_dma_retention.ko
    saved_kind=$(_activation_path_kind "$saved") || return
    if [ "$saved_kind" = f ]; then
        id1=$(activation_root stat -L -c '%d:%i' -- "$saved") &&
            id2=$(activation_root stat -L -c '%d:%i' -- "$2") || return
        [ "$id1" != "$id2" ] || return 0
    fi
    activation_root install -d -m 0700 -- "$1/replacement" && activation_root cp -- "$2" "$saved"
)

activation_preflight_retention() (
    [ "$#" -eq 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    activation_record_replacement "$1" "$2" || return
    policy=$(configured_retention_policy) || return
    _activation_write_atomic "$1/replacement/retention-policy" "$policy" || return
    prepare_dma_retention_with_policy preflight "$1/replacement/nvidia_rs_dma_retention.ko" ${policy:+"$policy"}
)

activation_load_recorded_retention() (
    [ "$#" -eq 1 ] && [ -n "$1" ] || return 1
    policy=$(activation_root cat -- "$1/replacement/retention-policy") || return
    prepare_dma_retention_with_policy load "$1/replacement/nvidia_rs_dma_retention.ko" ${policy:+"$policy"}
)

activation_restore_snapshot() (
    [ -n "${restore_dir:-}" ] || return 1
    override='' core=$nvdriver_sysfs_module_root/nvidia_rs
    snap_dir=$(activation_snapshot_root "$restore_dir") || return
    no_core=$(_activation_path_kind "$snap_dir/no-core") || return
    if [ "$no_core" = f ]; then activation_loader --recover-pair "$restore_dir"; return; fi
    if [ -d "$core" ]; then activation_previous_core_is_loaded && activation_loader --recover-pair "$restore_dir"; return; fi
    has_id=$(_activation_path_kind "$snap_dir/parameter.activation_id") || return
    if [ "$has_id" = f ]; then
        [ -n "${restore_activation_id:-}" ] || return 1
        override="activation_id=$restore_activation_id"
    else
        [ -n "${legacy_restore_pending:-}" ] && activation_root touch -- "$legacy_restore_pending" || return
    fi
    activation_loader --recover-pair "$restore_dir" "$override" "${activation_restore_target:-}" || return
    if [ -z "$override" ]; then
        [ -n "${restored_core_snapshot:-}" ] && restored=$(activation_identity "$core") &&
            _activation_write_atomic "$restored_core_snapshot" "$restored" || return
    fi
    activation_previous_core_is_loaded || {
        echo "ABORT: recovery incomplete; the loaded nvidia_rs core differs from the saved activation." >&2; return 1
    }
)

activation_recover_disk() (
    [ -n "${disk_rollback_done:-}" ] || return 1
    done_kind=$(_activation_path_kind "$disk_rollback_done") || return
    [ "$done_kind" != f ] || return 0
    activation_restore_files && activation_restore_configuration && activation_root touch -- "$disk_rollback_done"
)

activation_recover_devices() {
    [ "$#" -eq 3 ] && [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] || return 1
    "$1" || return
    if [ -d "$nvdriver_sysfs_module_root/nvidia_rs" ] && ! activation_previous_core_is_loaded; then
        activation_remove_replacement "$2" || return
    fi
    "$1" || return
    activation_restore_snapshot || return
    "$3"
}

activation_recover() {
    activation_recover_disk || return
    [ "${journal_kind:-}" = disk ] || activation_recover_devices "$@"
}

activation_reload_udev_rules() (
    activation_root udevadm control --reload-rules || return
    [ "${1:-}" = activation ] || return 0
    activation_root udevadm trigger --settle --action=add --subsystem-match=nvidia-rs-compat \
        --sysname-match='nvidiactl' --sysname-match='nvidia[0-9]*' \
        --sysname-match='nvidia-rs-rmapi-gpu[0-9]*' --sysname-match='nvidia-rs-uvm' || return
    activation_root udevadm trigger --settle --action=add --subsystem-match=misc --sysname-match='nvidia-rs-*' || return
    records=$(activation_snapshot_bindings) || return
    while read -r bdf _identity || [ -n "$bdf" ]; do
        [ -n "$bdf" ] || continue
        validate_retention_policy_value "$bdf" || return 1
        device=$(_activation_readlink_line -f "$nvdriver_sysfs_pci_root/drivers/nvidia_rs/$bdf") || return
        activation_root udevadm trigger --settle --action=add --subsystem-match=drm --parent-match="$device" \
            --sysname-match='card[0-9]*' --sysname-match='renderD[0-9]*' || return
    done <<RECORD
$records
RECORD
)

activation_stage_reload_pair() (
    [ "$#" -eq 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    core=$1 destination=$2
    if [ ! -f "$core" ] || [ ! -r "$core" ]; then
        echo "ABORT: cannot read staged nvidia_rs module $core." >&2; return 1
    fi
    retention=$(dirname -- "$core")/nvidia_rs_dma_retention.ko
    if [ ! -f "$retention" ] || [ ! -r "$retention" ]; then
        echo "ABORT: cannot read staged nvidia_rs_dma_retention module $retention." >&2; return 1
    fi
    created=''
    trap '[ -z "$created" ] || rm -rf -- "$created" >/dev/null 2>&1 || :' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    mkdir -- "$destination" || return
    created=$destination
    cp -- "$core" "$retention" "$destination/" || return
    created=''
)

activation_restore_pair() (
    [ "$#" -ge 1 ] && [ "$#" -le 3 ] && [ -n "$1" ] || return 1
    dir=$1 override=${2:-} target=${3:-}
    snap=$(activation_snapshot_root "$dir") || return
    bid_kind=$(_activation_path_kind "$snap/core-build-id") || return
    no_core_kind=$(_activation_path_kind "$snap/no-core") || return
    core_kind=$(_activation_path_kind "$nvdriver_sysfs_module_root/nvidia_rs") || return
    if [ "$core_kind" != d ]; then
        if [ "$bid_kind" = f ]; then
            module=$snap/nvidia_rs.ko
            if ! module_matches_build_id "$module" "$snap/core-build-id" ||
                ! restore_saved_retention "$dir" 1 ||
                ! restore_saved_module "$snap" nvidia_rs "$override" "$target"; then
                echo "ABORT: the previous module pair could not be restored. The nvidia_rs core is unloaded." >&2
                return 1
            fi
            echo "ABORT: activation refused; previous nvidia_rs core restored." >&2
            return 0
        fi
        [ "$no_core_kind" = f ] || { echo "ABORT: incomplete snapshot; missing core-build-id and no-core marker." >&2; return 1; }
    fi
    restore_saved_retention "$dir" 1
)

load_core_dependencies() (
    [ "$#" -eq 1 ] && [ -n "$1" ] || return 1
    dependencies=$(modinfo -F depends -- "$1") || return 1
    IFS=,
    set -f
    for dependency in $dependencies; do
        [ -n "$dependency" ] || continue
        case "$dependency" in
            nvidia_rs_dma_retention|nvidia-rs-dma-retention) ;;
            *) modprobe -- "$dependency" || return 1 ;;
        esac
    done
)

activation_activate_snapshot() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    snapshot=$1 module=$2; shift 2
    verify_retention_rollback_snapshot "$snapshot" || return
    activation_activate_recorded_core "$snapshot" "$module" "$@"
)

activation_activate_recorded_core() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    snapshot=$1 module=$2; shift 2
    load_core_dependencies "$module" || return
    activation_load_recorded_retention "$snapshot" || return
    insmod_with_supported_nvdriver_args "$module" "$@"
)

activation_load_staged() (
    [ "$#" -ge 2 ] && [ -n "$1" ] || return 1
    case "$2" in --staged|--retention) ;; *) return 1 ;; esac
    tool_dir=$1 mode=$2; shift 2
    snapshot=${NVDRIVER_ACTIVATION_SNAPSHOT:-}
    if [ "${1:-}" = --rollback-snapshot ]; then
        [ "$#" -ge 2 ] && [ -n "$2" ] || return 1
        snapshot=$2
        verify_retention_rollback_snapshot "$snapshot" || return
        shift 2
    elif [ -n "$snapshot" ]; then
        running_module_matches_build nvidia_rs_dma_retention "$snapshot/replacement/nvidia_rs_dma_retention.ko" || return
    fi
    module=$(dma_retention_pair_member "$tool_dir" nvidia_rs) || return
    retention=$(dma_retention_pair_member "$tool_dir" nvidia_rs_dma_retention) || return
    pair_dir=$(mktemp -d -- "${TMPDIR:-/tmp}/nvdriver-pair.XXXXXX") || return
    trap 'rm -rf -- "$pair_dir"' EXIT
    trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP
    copy_verified_dma_retention_pair "$tool_dir" "$pair_dir" "${module##*/}" "${retention##*/}" || return
    module=$pair_dir/${module##*/}
    retention=$pair_dir/${retention##*/}
    if [ -n "$snapshot" ]; then
        retention_image=$retention
        case "$retention_image" in
            *.ko.gz|*.ko.xz|*.ko.zst)
                retention_image=$pair_dir/nvidia_rs_dma_retention.ko
                copy_module_image "$retention" "$retention_image" || return
                ;;
        esac
        if ! cmp -s -- "$retention_image" "$snapshot/replacement/nvidia_rs_dma_retention.ko"; then
            echo "ABORT: the staged DMA retention image differs from the activation record." >&2
            return 1
        fi
        if [ "$mode" = --retention ]; then
            activation_load_recorded_retention "$snapshot"
            return
        fi
        activation_activate_recorded_core "$snapshot" "$module" "$@"
        return
    fi
    if [ "$mode" = --retention ]; then
        prepare_dma_retention dependency "$retention" "$@"
    else
        load_core_dependencies "$module" || return
        activate_dma_retention_pair_preserving "$retention" insmod_with_supported_nvdriver_args "$module" "$@"
    fi
)

activation_load_from_path() (
    [ "$#" -ge 1 ] && [ -n "$1" ] || return 1
    module=$1; shift
    retention=$(dirname -- "$module")/nvidia_rs_dma_retention.ko
    load_core_dependencies "$module" || return
    activate_dma_retention_pair_preserving "$retention" insmod -- "$module" "$@"
)

load_dma_retention_pair() {
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    with_dma_retention_lock activate_dma_retention_pair "$@"
}

activate_dma_retention_pair() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    retention=$1; shift
    activate_dma_retention_pair_transaction load "$retention" "$@"
)

activate_dma_retention_pair_preserving() (
    [ "$#" -ge 2 ] && [ -n "$1" ] && [ -n "$2" ] || return 1
    activate_dma_retention_pair_transaction preserve "$@"
)

activate_dma_retention_pair_transaction() (
    [ "$#" -ge 3 ] && [ -n "$1" ] && [ -n "$2" ] && [ -n "$3" ] || return 1
    mode=$1 retention=$2; shift 2
    sysfs=$nvdriver_sysfs_module_root/nvidia_rs_dma_retention
    policy=$(configured_retention_policy) || return
    instance=''; previous_policy=''
    sysfs_kind=$(_activation_path_kind "$sysfs") || return
    if [ "$sysfs_kind" = d ]; then
        instance=$(activation_root stat -c '%d:%i' -- "$sysfs") || return
        param_kind=$(_activation_path_kind "$sysfs/parameters/retained_dma_flr") || return
        if [ -n "$policy" ] && [ "$param_kind" != n ]; then
            read_module_parameter "$sysfs/parameters/retained_dma_flr" || return
            previous_policy="retained_dma_flr=$parameter_value"
        fi
    fi
    activation_status=0; prepared=0
    if prepare_dma_retention_with_policy "$mode" "$retention" ${policy:+"$policy"}; then
        prepared=1
        "$@" || activation_status=$?
    else
        activation_status=$?
    fi
    [ "$activation_status" -ne 0 ] || return 0
    if [ -z "$instance" ] && [ "$prepared" -eq 1 ]; then
        remove_introduced_retention "$retention" ||
            echo "ABORT: could not remove DMA retention after failed core activation." >&2
    elif [ -n "$previous_policy" ] && [ "$previous_policy" != "$policy" ]; then
        current_instance=$(activation_root stat -c '%d:%i' -- "$sysfs" 2>/dev/null) || current_instance=''
        if [ "$current_instance" != "$instance" ] || ! apply_retention_policy "$previous_policy"; then
            echo "ABORT: could not restore DMA retention policy after failed core activation." >&2
        fi
    fi
    return "$activation_status"
)
