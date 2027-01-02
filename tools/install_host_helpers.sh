#!/bin/bash
# SPDX-License-Identifier: MIT
# Sourced by install.sh. Separate the shared-host policy from the build and
# hardware operations so it can be tested without loading modules or mounting.
nvdriver_default_char_aliases() {
  if [ "$1" = "0" ] && [ "$2" = "0" ]; then
    printf '0\n'
  else
    printf '1\n'
  fi
}

nvdriver_stop_persistenced() {
  PERSISTENCED_WAS_ACTIVE=0
  # A stock-owned daemon belongs to the existing driver in coexistence mode.
  if [ "$1" = "1" ]; then
    if systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
      PERSISTENCED_WAS_ACTIVE=1
    fi
    sudo systemctl stop nvidia-persistenced 2>/dev/null || true
  fi
}

# Pause NVIDIA Container Toolkit's path-triggered CDI refresh during stock
# replacement (#4053): depmod rewrites modules.dep before modprobe nvidia_rs,
# which otherwise fires nvidia-cdi-refresh.service and reloads stock nvidia.
nvdriver_cdi_unit_loaded() {
  local load_state
  load_state=$(systemctl show -p LoadState --value "$1" 2>/dev/null || true)
  [ "$load_state" = "loaded" ]
}

nvdriver_cdi_unit_active_or_activating() {
  local state=""
  if state=$(systemctl is-active "$1" 2>/dev/null); then
    return 0
  fi
  case "$state" in
    active|activating|reloading) return 0 ;;
  esac
  return 1
}

nvdriver_cdi_pause_lock_acquire() {
  local lock="${NVDRIVER_CDI_PAUSE_LOCK:-/run/lock/nvdriver-cdi-refresh.lock}"
  local tries="${NVDRIVER_CDI_PAUSE_LOCK_TRIES:-60}"
  if [ "${CDI_PAUSE_LOCK_HELD:-0}" = "1" ]; then
    return 0
  fi
  sudo mkdir -p -- "$(dirname -- "$lock")" 2>/dev/null || true
  while ! sudo mkdir -- "$lock" 2>/dev/null; do
    tries=$((tries - 1))
    if [ "$tries" -le 0 ]; then
      echo "ABORT: cannot acquire $lock for CDI refresh pause coordination." >&2
      return 1
    fi
    sleep 1
  done
  CDI_PAUSE_LOCK_HELD=1
}

nvdriver_cdi_pause_lock_release() {
  local lock="${NVDRIVER_CDI_PAUSE_LOCK:-/run/lock/nvdriver-cdi-refresh.lock}"
  if [ "${CDI_PAUSE_LOCK_HELD:-0}" = "1" ]; then
    CDI_PAUSE_LOCK_HELD=0
    sudo rmdir -- "$lock" 2>/dev/null || true
  fi
}

nvdriver_stop_cdi_refresh() {
  local owner_file="${NVDRIVER_CDI_PAUSE_OWNER:-/run/lock/nvdriver-cdi-refresh.owner}"
  local path_loaded=0 path_active=0 prior_paused=0 service_loaded=0
  CDI_REFRESH_PATH_WAS_ACTIVE=0
  CDI_REFRESH_PAUSE_TOKEN=""
  CDI_REFRESH_PATH_RESTORED=0
  CDI_PAUSE_LOCK_HELD="${CDI_PAUSE_LOCK_HELD:-0}"
  if [ "$1" != "1" ] || ! command -v systemctl >/dev/null 2>&1; then
    return 0
  fi
  if nvdriver_cdi_unit_loaded nvidia-cdi-refresh.path; then
    path_loaded=1
  fi
  if nvdriver_cdi_unit_loaded nvidia-cdi-refresh.service; then
    service_loaded=1
  fi
  if [ "$path_loaded" = "0" ] && [ "$service_loaded" = "0" ] && ! sudo test -f "$owner_file" 2>/dev/null; then
    return 0
  fi
  nvdriver_cdi_pause_lock_acquire || return 1
  if sudo test -f "$owner_file" 2>/dev/null; then
    prior_paused=1
  fi
  if [ "$path_loaded" = "1" ] && nvdriver_cdi_unit_active_or_activating nvidia-cdi-refresh.path; then
    path_active=1
    if ! sudo systemctl stop nvidia-cdi-refresh.path 2>/dev/null; then
      nvdriver_cdi_pause_lock_release
      echo "ABORT: failed to stop nvidia-cdi-refresh.path; stop it before replacing stock nvidia." >&2
      return 1
    fi
    CDI_REFRESH_PATH_WAS_ACTIVE=1
  fi
  if [ "$path_active" = "1" ] || [ "$prior_paused" = "1" ]; then
    CDI_REFRESH_PAUSE_TOKEN="$$-${RANDOM:-0}"
    if ! printf '%s\n' "$CDI_REFRESH_PAUSE_TOKEN" | sudo tee "$owner_file" >/dev/null 2>&1; then
      CDI_REFRESH_PAUSE_TOKEN=""
      nvdriver_cdi_pause_lock_release
      echo "ABORT: failed to record CDI refresh pause ownership at $owner_file." >&2
      return 1
    fi
    CDI_REFRESH_PATH_WAS_ACTIVE=1
  fi
  # Stop an activating or active oneshot refresh service without an is-active guard (#4053).
  if [ "$service_loaded" = "1" ]; then
    if ! sudo systemctl stop nvidia-cdi-refresh.service 2>/dev/null; then
      nvdriver_cdi_pause_lock_release
      echo "ABORT: failed to stop nvidia-cdi-refresh.service; wait for it to finish or stop it before replacing stock nvidia." >&2
      return 1
    fi
  fi
  nvdriver_cdi_pause_lock_release
}

nvdriver_restore_cdi_refresh() {
  local refresh_service="${1:-0}"
  local owner_file="${NVDRIVER_CDI_PAUSE_OWNER:-/run/lock/nvdriver-cdi-refresh.owner}"
  local current_owner=""
  CDI_REFRESH_PATH_RESTORED=0
  if [ "${CDI_REFRESH_PATH_WAS_ACTIVE:-0}" != "1" ]; then
    nvdriver_cdi_pause_lock_release
    return 0
  fi
  if ! nvdriver_cdi_pause_lock_acquire; then
    echo "WARN: could not acquire CDI pause lock to restore nvidia-cdi-refresh.path; check 'systemctl status nvidia-cdi-refresh.path'." >&2
    return 0
  fi
  if [ -n "${CDI_REFRESH_PAUSE_TOKEN:-}" ] && sudo test -f "$owner_file" 2>/dev/null; then
    current_owner=$(sudo cat -- "$owner_file" 2>/dev/null || true)
    if [ -n "$current_owner" ] && [ "$current_owner" != "$CDI_REFRESH_PAUSE_TOKEN" ]; then
      # A newer overlapping installer claimed pause ownership; leave the path paused for it.
      CDI_REFRESH_PATH_WAS_ACTIVE=0
      nvdriver_cdi_pause_lock_release
      return 0
    fi
  fi
  if sudo systemctl start nvidia-cdi-refresh.path 2>/dev/null; then
    sudo rm -f -- "$owner_file" 2>/dev/null || true
    CDI_REFRESH_PATH_WAS_ACTIVE=0
    CDI_REFRESH_PATH_RESTORED=1
    if [ "$refresh_service" = "1" ]; then
      sudo systemctl start nvidia-cdi-refresh.service 2>/dev/null || \
        echo "WARN: nvidia-cdi-refresh.service did not refresh; run 'sudo systemctl restart nvidia-cdi-refresh.service'." >&2
    fi
  else
    echo "WARN: nvidia-cdi-refresh.path did not restart; check 'systemctl status nvidia-cdi-refresh.path'." >&2
  fi
  nvdriver_cdi_pause_lock_release
}

# Refuse to report a replacement install verified if stock nvidia reloaded
# during the install window or remained pinned with no boot-time takeover (#4053).
nvdriver_verify_stock_absent() {
  local unload_stock="$1" autoload="$2" configure_modprobe="$3" stock_was_pinned="$4" module_root="$5"
  if [ "$unload_stock" != "1" ]; then
    return 0
  fi
  if [ ! -d "$module_root/nvidia" ] || [ -L "$module_root/nvidia" ]; then
    return 0
  fi
  if [ "$stock_was_pinned" != "1" ]; then
    echo "ABORT: stock nvidia reloaded during install and reclaimed the GPU; nvidia_rs is not active." >&2
    return 1
  fi
  if [ "$autoload" != "1" ] && [ "$configure_modprobe" = "1" ]; then
    echo "ABORT: stock nvidia is still pinned and AUTOLOAD=0 does not switch drivers at boot; stop GPU users and rerun, or pass AUTOLOAD=1." >&2
    return 1
  fi
  return 0
}

nvdriver_owns_devnode_mount() {
  local dst="$1" root="$2" src="" src_identity dst_identity name index
  name=$(basename -- "$dst")
  case "$name" in
    nvidiactl) src="$root/nvidia-rs-rmapi-ctl" ;;
    nvidia-uvm) src="$root/nvidia-rs-uvm" ;;
    nvidia-modeset) src="$root/nvidia-rs-modeset" ;;
    nvidia[0-9]*)
      index=$(printf "%s" "$name" | cut -c7-)
      [[ "$index" =~ ^[0-9]+$ ]] || return 1
      src="$root/nvidia-rs-rmapi-gpu$index" ;;
    *) return 1 ;;
  esac
  # A bind mount exposes the same filesystem object, not just the same rdev.
  # Unknown/stale sources are deliberately not treated as ours.
  [ -c "$src" ] && [ -c "$dst" ] || return 1
  src_identity=$(stat -Lc '%d:%i' -- "$src") || return 1
  dst_identity=$(stat -Lc '%d:%i' -- "$dst") || return 1
  [ "$src_identity" = "$dst_identity" ]
}

nvdriver_detach_install_nodes() {
  local root="$1" bind_nodes="$2" unload_stock="$3" f
  for f in "$root"/nvidia[0-9]* "$root"/nvidiactl "$root"/nvidia-uvm "$root"/nvidia-modeset; do
    mountpoint -q "$f" 2>/dev/null || continue
    # Full replacement retains the existing behavior; coexistence detaches
    # only a mount whose live source is provably an nvdriver node.
    if { [ "$bind_nodes" != "0" ] || [ "$unload_stock" != "0" ]; } ||
      nvdriver_owns_devnode_mount "$f" "$root"; then
      sudo umount "$f" 2>/dev/null || true
    fi
  done
}

nvdriver_udev_rules() {
  local aliases="$1"
  cat <<'EOF'
# Managed by nvdriver ./install.sh (set CONFIGURE_UDEV=0 to opt out)
# Note: /dev/nvidia* symlinks are intentionally omitted because nvidia-ctk cdi generate skips
# symlinks (#158); nvdriver-devnodes.service creates real bind mounts at boot.
EOF
  if [ "$aliases" = "1" ]; then
    cat <<'EOF'
# /dev/char/195:* symlinks are published so NVML char-major-195 lookups succeed (#178).
KERNEL=="nvidia-rs-rmapi-ctl", MODE="0666", SYMLINK+="char/195:255"
KERNEL=="nvidia-rs-uvm", MODE="0666", SYMLINK+="char/504:0"
KERNEL=="nvidia-rs-modeset", MODE="0666", SYMLINK+="char/195:254"
KERNEL=="nvidia-rs-rmapi-gpu[0-9]*", MODE="0666", SYMLINK+="char/195:%n"
EOF
  else
    cat <<'EOF'
# Coexistence: keep permissions, but do not claim stock driver's /dev/char aliases.
KERNEL=="nvidia-rs-rmapi-ctl", MODE="0666"
KERNEL=="nvidia-rs-uvm", MODE="0666"
KERNEL=="nvidia-rs-modeset", MODE="0666"
KERNEL=="nvidia-rs-rmapi-gpu[0-9]*", MODE="0666"
EOF
  fi
  cat <<'EOF'
# Standalone DRM KMS/render nodes exposed by nvidia_rs_drm
SUBSYSTEM=="drm", KERNEL=="card[0-9]*", DRIVERS=="nvidia_rs", MODE="0660"
SUBSYSTEM=="drm", KERNEL=="renderD[0-9]*", DRIVERS=="nvidia_rs", MODE="0666"
SUBSYSTEM=="drm", KERNEL=="card[0-9]*|renderD[0-9]*", DRIVERS=="nvidia_rs", TEST!="/etc/udev/rules.d/62-nvdriver-dev.rules", TEST!="/run/udev/rules.d/62-nvdriver-dev.rules", TAG+="uaccess"
EOF
}

# A permission-only policy must be adopted before any new nvdriver device
# event. Do not silently keep a stale stock-alias-publishing udev policy.
# If a prior replacement install left nvdriver loaded, do not assume an
# active persistence daemon belongs to stock. This is a conservative preflight
# for an ambiguous live transition, not a restriction on fresh coexistence.
nvdriver_guard_live_persistence() {
  local unload_stock="$1" module_root="$2"
  if [ "$unload_stock" = "0" ] && [ -d "$module_root/nvidia_rs" ] &&
     systemctl is-active --quiet nvidia-persistenced 2>/dev/null; then
    echo "ABORT: nvdriver is already loaded and persistence is active; ownership must be resolved before teardown." >&2
    echo "Verify the daemon holds no nvdriver device references and use an independently prepared idle test environment before retrying." >&2
    return 1
  fi
  return 0
}

# Hold the existing policy-directory inode for the entire cooperating
# installer transition. No lock file creation, chmod or privileged shell.
nvdriver_lock_udev() {
  exec {NVDRIVER_UDEV_LOCK_FD}<"$1" || return 1
  if ! flock -n "$NVDRIVER_UDEV_LOCK_FD"; then
    echo "ABORT: another nvdriver policy transition is active." >&2
    exec {NVDRIVER_UDEV_LOCK_FD}<&-
    return 1
  fi
}

nvdriver_finish_udev() {
  local action="$1" current displaced
  [ -n "${NVDRIVER_UDEV_BACKUP:-}" ] || return 0
  if [ "$action" = rollback ]; then
    # The staged inode remains linked in the private directory. It lets
    # the EXIT trap recognize publication even before the flag is assigned.
    if [ "$NVDRIVER_UDEV_PUBLISHED" = 0 ] &&
       { sudo test -L "$NVDRIVER_UDEV_RULES" ||
         ! sudo test "$NVDRIVER_UDEV_RULES" -ef "$NVDRIVER_UDEV_BACKUP/next"; }; then
      nvdriver_restore_unpublished
      return 1
    fi
    displaced="$NVDRIVER_UDEV_BACKUP/displaced"
    # Preserve the actual directory entry we remove. A non-cooperating
    # administrator can replace the file after the first digest check.
    # Never overwrite a newly published entry when restoring either file.
    if ! sudo test -e "$displaced" && ! sudo test -L "$displaced"; then
      if sudo test -L "$NVDRIVER_UDEV_RULES" || ! sudo test -f "$NVDRIVER_UDEV_RULES" ||
         ! sudo test "$NVDRIVER_UDEV_RULES" -ef "$NVDRIVER_UDEV_BACKUP/next"; then
        echo "ABORT: policy changed outside this transition; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      fi
      current=$(sudo sha256sum -- "$NVDRIVER_UDEV_RULES") || return 1
      if [ "$(printf %s "$current" | cut -d " " -f 1)" != "$NVDRIVER_UDEV_NEXT_SHA" ]; then
        echo "ABORT: policy changed outside this transition; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      fi
      # Both paths reside on the same filesystem; the destination is private.
      sudo mv -T -- "$NVDRIVER_UDEV_RULES" "$displaced" || return 1
    fi
    if sudo test -L "$displaced" || ! sudo test -f "$displaced" ||
       ! sudo test "$displaced" -ef "$NVDRIVER_UDEV_BACKUP/next" ||
       ! current=$(sudo sha256sum -- "$displaced") ||
       [ "$(printf %s "$current" | cut -d " " -f 1)" != "$NVDRIVER_UDEV_NEXT_SHA" ]; then
      # Link is a no-clobber filesystem operation. Preserve the displaced
      # entry even if another writer already recreated the live name.
      sudo ln -P -T -- "$displaced" "$NVDRIVER_UDEV_RULES" ||
        echo "WARN: could not restore displaced policy; recover it from $displaced" >&2
      sudo udevadm control --reload-rules || true
      echo "ABORT: displaced policy was not ours; retained $NVDRIVER_UDEV_BACKUP" >&2
      return 1
    fi
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo ln -P -T -- "$NVDRIVER_UDEV_BACKUP/publication-prior" "$NVDRIVER_UDEV_RULES" || {
        echo "ABORT: live policy recreated during rollback; retained $NVDRIVER_UDEV_BACKUP" >&2
        return 1
      }
      sudo rm -- "$NVDRIVER_UDEV_BACKUP/prior" "$NVDRIVER_UDEV_BACKUP/publication-prior" || return 1
    elif sudo test -e "$NVDRIVER_UDEV_RULES" || sudo test -L "$NVDRIVER_UDEV_RULES"; then
      echo "ABORT: live policy recreated during rollback; retained $NVDRIVER_UDEV_BACKUP" >&2
      return 1
    fi
    sudo rm -- "$displaced" || return 1
    sudo udevadm control --reload-rules || echo "WARN: restored policy reload failed; verify daemon adoption." >&2
  elif [ "$action" = commit ]; then
    if [ "$NVDRIVER_UDEV_HAD_PRIOR" = 1 ]; then
      sudo rm -- "$NVDRIVER_UDEV_BACKUP/prior" "$NVDRIVER_UDEV_BACKUP/publication-prior" || return 1
    fi
  else
    return 1
  fi
  sudo rm -- "$NVDRIVER_UDEV_BACKUP/next" || return 1
  sudo rmdir -- "$NVDRIVER_UDEV_BACKUP" || echo "WARN: retained backup $NVDRIVER_UDEV_BACKUP" >&2
  NVDRIVER_UDEV_BACKUP=
}

# Never overwrite a concurrent writer when restoring an entry displaced
# before publication. Keep all evidence if the live name is occupied.
nvdriver_restore_unpublished() {
  local prior="$NVDRIVER_UDEV_BACKUP/publication-prior"
  if sudo test -e "$prior" || sudo test -L "$prior"; then
    if sudo test "$prior" -ef "$NVDRIVER_UDEV_RULES" &&
       ! sudo test -L "$prior" && ! sudo test -L "$NVDRIVER_UDEV_RULES"; then
      :
    elif ! sudo ln -P -T -- "$prior" "$NVDRIVER_UDEV_RULES"; then
      echo "WARN: cannot restore displaced policy without overwriting; recover from $prior" >&2
    fi
    sudo udevadm control --reload-rules || true
  fi
  echo "ABORT: policy publication incomplete; retained $NVDRIVER_UDEV_BACKUP" >&2
  NVDRIVER_UDEV_BACKUP=
}

nvdriver_configure_udev() {
  local aliases="$1" rules="$2" retain="${3:-commit}" backup had_prior=0 digest prior_identity current_identity
  # Respect administrator masks and custom symlinks. Never activate rules
  # by replacing a symlink (including /dev/null) with a regular file.
  if sudo test -L "$rules"; then
    echo "ABORT: existing udev policy is a symlink; preserve it and resolve policy explicitly." >&2
    return 1
  fi
  [ -z "${NVDRIVER_UDEV_BACKUP:-}" ] || return 1
  backup=$(sudo mktemp -d -- "$(dirname -- "$rules")/.nvdriver-policy.XXXXXXXX") || return 1
  if sudo test -e "$rules"; then
    if ! sudo test -f "$rules" || sudo test -L "$rules" ||
       ! prior_identity=$(sudo stat -c '%d:%i:%f:%u:%g:%s:%y' -- "$rules") ||
       ! sudo cp -a -- "$rules" "$backup/prior" ||
       sudo test -L "$backup/prior" || ! sudo test -f "$backup/prior"; then
      echo "ABORT: could not preserve prior udev policy; retained $backup" >&2
      return 1
    fi
    had_prior=1
  fi
  if ! nvdriver_udev_rules "$aliases" | sudo tee "$backup/next" >/dev/null ||
     ! sudo chmod 0644 "$backup/next"; then
    echo "ABORT: udev policy staging failed; retained $backup" >&2
    return 1
  fi
  digest=$(sudo sha256sum -- "$backup/next") || return 1
  # Arm rollback before moving the live entry or linking the staged inode.
  # A signal immediately after either operation sees complete metadata.
  NVDRIVER_UDEV_RULES="$rules"
  NVDRIVER_UDEV_HAD_PRIOR="$had_prior"
  NVDRIVER_UDEV_NEXT_SHA=$(printf %s "$digest" | cut -d " " -f 1)
  NVDRIVER_UDEV_PUBLISHED=0
  NVDRIVER_UDEV_BACKUP="$backup"
  if [ "$had_prior" = 1 ]; then
    # Move the actual entry to a private name, not merely a stale copy.
    # Validate after displacement, including type, inode and contents.
    if ! sudo mv -T -- "$rules" "$backup/publication-prior" ||
       sudo test -L "$backup/publication-prior" ||
       ! sudo test -f "$backup/publication-prior" ||
       ! current_identity=$(sudo stat -c '%d:%i:%f:%u:%g:%s:%y' -- "$backup/publication-prior") ||
       [ "$current_identity" != "$prior_identity" ] ||
       ! sudo cmp -s -- "$backup/prior" "$backup/publication-prior"; then
      nvdriver_restore_unpublished
      return 1
    fi
  fi
  # link(2) fails if any entry appeared at the live name, including a mask.
  # Retain next as an inode witness until commit or completed rollback.
  if ! sudo ln -P -T -- "$backup/next" "$rules"; then
    nvdriver_restore_unpublished
    return 1
  fi
  NVDRIVER_UDEV_PUBLISHED=1
  if ! sudo udevadm control --reload-rules; then
    if [ "$aliases" = "0" ]; then
      nvdriver_finish_udev rollback || echo "ABORT: rollback failed; inspect retained $backup" >&2
      return 1
    fi
    echo "WARN: udev rule reload failed; verify device permissions." >&2
  fi
  if [ "$retain" != retain ]; then
    nvdriver_finish_udev commit || return 1
  fi
  return 0
}

# Parse once using shell whitespace splitting, not shell evaluation or globbing.
# Loading and verification consume the same literal argument vector.
nvdriver_parse_modprobe_args() {
  local normalized
  normalized=$(printf %s "$1" | tr '\n' ' ') || return 1
  IFS=$' \t\n' read -r -a nvdriver_modprobe_args <<< "$normalized"
}

# Kernel module parameters are processed in order: the last assignment wins.
# Normalize a matching pair of double quotes without evaluating shell syntax.
nvdriver_effective_pci_target() {
  local arg target="*"
  for arg in "$@"; do
    case "$arg" in
      pci_target=*|pci-target=*) target=${arg#*=} ;;
    esac
  done
  if [[ "$target" == \"*\" ]]; then
    target=${target#\"}
    target=${target%\"}
  fi
  printf '%s' "$target"
}

# Read-only ownership check, not a transfer of PCI ownership.
nvdriver_verify_target() {
  local pci_root="$1" bdf="$2" driver
  [[ "$bdf" =~ ^[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-1][0-9a-fA-F]\.[0-7]$ ]] || return 1
  bdf=$(printf %s "$bdf" | tr A-F a-f)
  driver=$(readlink -f -- "$pci_root/devices/$bdf/driver") || return 1
  [ "$driver" = "$pci_root/drivers/nvidia_rs" ] && [ -d "$driver" ]
}
