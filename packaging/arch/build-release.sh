#!/usr/bin/env bash
# SPDX-License-Identifier: LicenseRef-MITNC-1.1
# Build the native Arch linux modules in a checkout; write an archive only.
set -euo pipefail

tag=${1:?usage: build-release.sh vVERSION OUTPUT_DIRECTORY}
output=${2:?missing output directory}
if [[ $# != 2 || ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][a-zA-Z0-9.-]+)?$ ]]; then
    echo "Invalid arguments or release tag" >&2
    exit 1
fi
if [[ $output != /* ]]; then
    output="$PWD/$output"
fi
cd "$(dirname "$0")/../.."
[[ $(uname -m) == x86_64 ]] || { echo "Expected Arch Linux x86_64" >&2; exit 1; }

headers=$(pacman -Q linux-headers)
kernel_version=${headers#linux-headers }
[[ $headers == "linux-headers $kernel_version" && -n $kernel_version ]]
[[ $(pacman -Q linux) == "linux $kernel_version" ]] || {
    echo "The linux and linux-headers package versions differ" >&2
    exit 1
}
header_files=$(pacman -Qlq linux-headers)
mapfile -t trees < <(awk '/^\/usr\/lib\/modules\/[^/]+\/build\/$/ { sub(/\/$/, ""); print }' <<< "$header_files")
[[ ${#trees[@]} == 1 ]] || { echo "Expected one linux header tree" >&2; exit 1; }
kernel_build=${trees[0]}
kernel_release=$(make -sC "$kernel_build" kernelrelease)
[[ $kernel_release =~ ^[a-zA-Z0-9][a-zA-Z0-9._+-]*$ && $kernel_build == "/usr/lib/modules/$kernel_release/build" ]] || {
    echo "Kernel release does not match the installed header tree" >&2
    exit 1
}

# DKMS is the canonical inventory. Refuse unexpected module names rather than
# silently dropping a future stock-name module or shipping an unverified file.
mapfile -t modules < <(sed -nE 's/^BUILT_MODULE_NAME\[[0-9]+\]="(nvidia_rs(_[a-zA-Z0-9]+)*)"$/\1/p' dkms.conf)
[[ ${#modules[@]} -gt 0 && ${#modules[@]} == "$(grep -c '^BUILT_MODULE_NAME\[' dkms.conf)" ]] || {
    echo "Unexpected native-module inventory in dkms.conf" >&2
    exit 1
}
[[ ${#modules[@]} == "$(printf '%s\n' "${modules[@]}" | sort -u | wc -l)" ]]
printf '%s\n' "${modules[@]}" | grep -Fxq nvidia_rs

mkdir -p "$output"
output=$(realpath "$output")
asset="nvdriver-$tag-arch-linux-x86_64.tar.zst"
[[ ! -e "$output/$asset" && ! -L "$output/$asset" &&
   ! -e "$output/$asset.sha256" && ! -L "$output/$asset.sha256" ]] || {
    echo "Refusing to replace an existing archive: $asset" >&2
    exit 1
}
stage=$(mktemp -d "$output/.nvdriver-native.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
payload="$stage/payload"
module_dir="$payload/usr/lib/modules/$kernel_release/extramodules"
mkdir -p "$module_dir"
# Honor the project's pinned toolchain and the caller's make job limit.
# This invokes the existing mandatory kernel module audit; no sudo or loading.
make KERNEL_SOURCES="$kernel_build" KERNEL_OUTPUT="$kernel_build" clean
make KERNEL_SOURCES="$kernel_build" KERNEL_OUTPUT="$kernel_build" modules
for module in "${modules[@]}"; do
    file="kernel-open/$module.ko"
    vermagic=$(modinfo -F vermagic "$file")
    [[ ${vermagic%% *} == "$kernel_release" ]] || {
        echo "Wrong kernel ABI for $module" >&2
        exit 1
    }
    zstd -q "$file" -o "$module_dir/$module.ko.zst"
done
printf 'linux_package_version=%s\nkernel_release=%s\n' "$kernel_version" "$kernel_release" > "$payload/kernel-release.txt"
install -m644 LICENSE NOTICE.txt "$payload/"
install -d "$payload/licenses"
install -m644 licenses/*.txt "$payload/licenses/"
tar --zstd -cf "$stage/$asset" -C "$payload" kernel-release.txt LICENSE NOTICE.txt licenses usr
(cd "$stage" && sha256sum "$asset" > "$asset.sha256")
# Link the completed files without overwriting any destination created in the
# meantime. This is an archive builder, not a release/deployment command.
ln -T -- "$stage/$asset.sha256" "$output/$asset.sha256"
if ! ln -T -- "$stage/$asset" "$output/$asset"; then
    [[ "$stage/$asset.sha256" -ef "$output/$asset.sha256" ]] && rm -f -- "$output/$asset.sha256"
    exit 1
fi
