#!/bin/bash
set -euo pipefail

repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$repo"

accept=${P4_ACCEPT_DIR:-target/p4-acceptance}
legacy=${P4_LEGACY_DIR:-target/p4-validation}
guest=${P4_GUEST_DIR:-"$accept/guest"}
base="$legacy/matched-vmfs"
init_script=${P4_INIT_SCRIPT:-tests/p4/matched_guest_init.sh}
shm_probe_src=${P4_SHM_PROBE_SRC:-tests/p4/matched_guest_shm_probe.c}
timeout_program=${P4_TIMEOUT_BIN:-$(command -v timeout || true)}

if [[ -z $timeout_program || ! -x $timeout_program ]] || [[ $("$timeout_program" --version 2>/dev/null) != "timeout (GNU coreutils)"* ]]; then
    echo "GNU coreutils timeout is required to bound guest process groups" >&2
    exit 1
fi
test -d "$base" || { echo "Missing base VM filesystem: $base" >&2; exit 1; }
test -f "$init_script" || { echo "Missing guest init script: $init_script (requires PR #3293 or P4_INIT_SCRIPT)" >&2; exit 1; }
test -f "$shm_probe_src" || { echo "Missing shm probe source: $shm_probe_src" >&2; exit 1; }

# Stage in a fresh directory so BusyBox links or probes from a previous build
# cannot survive into the image. Publish only after all inputs validate.
mkdir -p "$guest"
stage="" initramfs_tmp="" manifest_tmp=""
cleanup() { rm -rf -- ${stage:+"$stage"} ${initramfs_tmp:+"$initramfs_tmp"} ${manifest_tmp:+"$manifest_tmp"}; }
trap cleanup EXIT
stage=$(mktemp -d "$guest/.stage.XXXXXX")
initramfs_tmp=$(mktemp "$guest/.initramfs.cpio.gz.XXXXXX")
manifest_tmp=$(mktemp "$guest/.inputs.sha256.XXXXXX")

cp -a "$base/." "$stage/"
mkdir -p "$stage/accept" "$stage/bin"
install -m 0755 "$init_script" "$stage/init"
install -m 0755 "$timeout_program" "$stage/bin/p4-timeout"
"${CC:-cc}" -O2 -Wall -Wextra -Werror "$shm_probe_src" -o "$stage/bin/p4-shm-probe"
find "$stage" -exec touch -h -d '@0' {} +
(
    cd "$stage"
    LC_ALL=C find . -print0 | LC_ALL=C sort -z |
        cpio --null --reproducible --quiet -o -H newc --owner=0:0 |
        gzip -n -1
) > "$initramfs_tmp"

sha256sum \
    "$init_script" "$shm_probe_src" \
    "$legacy/guest-sys/boot/vmlinuz-5.15.0-204-generic" \
    "$legacy/qemu-root/usr/bin/qemu-system-x86_64" \
    "$legacy/qemu-root/usr/share/seabios/bios-256k.bin" \
    "$legacy"/guest-share/modules/{drm,nvidia,nvidia-uvm}.ko \
    "$legacy/guest-share/firmware/gp10x.fw" \
    "$legacy"/guest-share/bin/{nvidia-smi,native-hello} \
    "$legacy"/guest-share/lib/{libc.so.6,libcuda.so.1,libnvidia-ml.so.1,libnvidia-gpucomp.so.1,libnvidia-ptxjitcompiler.so.1} \
    "$legacy"/guest-share/cuda11/{libcublas.so.11,libcublasLt.so.11,libcufft.so.10,libcurand.so.10,libnvrtc.so.11.2,libnvrtc-builtins.so.11.8,libcusparse.so.11,libcusolver.so.11} \
    "$accept"/bin/{p4_smoke,native_hello.sm61.cubin,cuda_parity_suite,cuda_llm_engine_parity} \
    > "$manifest_tmp"

initramfs_sha=$(sha256sum < "$initramfs_tmp" | awk '{print $1}')
initramfs_path="$guest/initramfs.cpio.gz"
# Keep CR literal for GNU coreutils 8.32 compatibility (only \\ and \n escape).
if [[ $initramfs_path == *\\* || $initramfs_path == *$'\n'* ]]; then
    escaped_path=${initramfs_path//\\/\\\\}
    escaped_path=${escaped_path//$'\n'/\\n}
    printf '\\%s  %s\n' "$initramfs_sha" "$escaped_path" >> "$manifest_tmp"
else
    printf '%s  %s\n' "$initramfs_sha" "$initramfs_path" >> "$manifest_tmp"
fi
manifest_path="$guest/inputs.sha256"
(
    pub_state=0; backup_tmp="$guest/.initramfs.backup.$$"
    rollback_pub() {
        trap '' INT TERM HUP
        if [ "$pub_state" -eq 1 ]; then
            if [[ -f $backup_tmp ]]; then
                if ! mv -f -T "$backup_tmp" "$initramfs_path"; then
                    echo "Rollback failed; preserved backup at: $backup_tmp" >&2; return
                fi
            else rm -f -- "$initramfs_path" || true; fi
        fi
        rm -f -- "$backup_tmp"
    }
    trap rollback_pub EXIT; trap 'exit 143' TERM; trap 'exit 130' INT; trap 'exit 129' HUP
    flock 9
    for dst in "$initramfs_path" "$manifest_path"; do
        if [[ ( -e $dst || -L $dst ) && ( ! -f $dst || -L $dst ) ]]; then
            echo "Refusing to overwrite non-regular destination: $dst" >&2; exit 1
        fi
    done
    if [[ -f $initramfs_path ]]; then ln -f "$initramfs_path" "$backup_tmp"; fi
    trap '' INT TERM HUP
    pub_state=1; mv -f -T "$initramfs_tmp" "$initramfs_path"
    mv -f -T "$manifest_tmp" "$manifest_path"; pub_state=2
) 9< "$guest"
