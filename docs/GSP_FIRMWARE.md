# Persistent GSP firmware

nvdriver can load official signed GSP-RM images from a directory owned
independently of NVIDIA userspace packages. Keeping the images under
`/usr/lib/firmware/nvdriver/` preserves the releases used by nvdriver when
nvidia-utils replaces its own firmware files during an upgrade.

## Layout and lookup

Each release keeps its full version number:

```text
/usr/lib/firmware/nvdriver/580.178.04/gsp_tu10x.bin
/usr/lib/firmware/nvdriver/580.178.04/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/580.196.07/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.70.06/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.73.04/gsp_ga10x.bin
/usr/lib/firmware/nvdriver/620.85.02/gsp_ga10x.bin
```

For an existing request such as `nvidia/580.178.04/gsp_ga10x.bin`, the Linux
adapter first tries that stock name with the original `request_firmware` API,
including its configured userspace helper. Only `-ENOENT` tries the retained
`nvdriver/580.178.04/gsp_ga10x.bin` name with `request_firmware_direct`.
Stock firmware therefore takes precedence whether it comes from the firmware
search path or the helper. Other errors are returned to the caller. A configured
helper can delay the retained lookup; its complete request must finish first.
The retained image remains available when the stock request reports that the
selected release is absent, including after a userspace package upgrade.

The existing GPU family and runtime select the image and supported release:

| Selection | Image policy |
| --- | --- |
| Turing TU10x/TU11x and GA100 | `gsp_tu10x.bin` |
| GA10x, Ada, Hopper and Blackwell GSP image families | `gsp_ga10x.bin` |
| Unified R580 runtime | Configured 580.196.07 is preferred when matching Booters are supported; default 580.178.04. Auto mode may try the other R580 release on ENOENT. |
| Separate R620 runtime | Existing ABI-specific candidate order, with 620.70.06, 620.73.04 and 620.85.02 and the configured release hint |

The existing parser checks the image version and per-chip signature sections.
Hardware bring-up support remains specific to each GPU and runtime.
The configured driver version is stored separately from userspace-negotiated
version overrides, so negotiation does not change the selected release.
See [the image policy](../src/nvidia/src/gpu/gsp_image.rs) and
[the version store](../src/nvidia/src/rmapi/client.rs).

Booter, bootloader, scrubber and FMC images retain their existing paths and
release-specific loading rules. Private lookup applies to the two versioned
GSP-RM image names. A private 580.178.04 Booter therefore cannot shadow a
580.196.07 companion request.

### Selecting a release on the GA10x path

On `ga10x_gsp=1`, the [firmware selector](../kernel-open/nvidia/ga10x_adapter.c)
defaults to `ga10x_gsp_rm=580`. Installing newer firmware leaves that default
unchanged. With `ga10x_gsp_rm=auto`, the next module load selects the newest
compiled-in [profile](DRIVER_PROFILES.md#selecting-a-profile) with both
`nvidia/<release>/gsp_ga10x.bin` and `nvidia/<release>/ucodes_ga10x.bin`
visible in the firmware search directories. The `nvdriver/<release>/` image
store above is a load-time fallback; an image present only there does not
make a profile eligible for `auto`. An incomplete pair is skipped, so an older
complete profile can still be selected. If no compiled-in profile has both
files, the driver logs a warning and keeps the R580 path. GMCAPI profiles (including
R620) boot only on AD10x and GB20x. Keep `580` on every GA10x GPU. The
`gsp_abi` parameter applies to the separate `gsp_bringup` path.

On GA10x, installing only R620 firmware leaves the R580 image missing. If
first open reports `matching release image missing` (`-ENOENT`), check the
requested release in the firmware loader's log and install its image using the
procedure below. For example, GA107 on the default configuration (`driver_version=auto`)
needs an R580 image such as `nvdriver/580.178.04/gsp_ga10x.bin` or
`nvdriver/580.196.07/gsp_ga10x.bin` when the stock copy is absent.

Successful module loading and PCI/DMA setup do not establish that the image
was found at first open. In the [RTX 3050 Ti Laptop report (#1849)](https://github.com/nvdriver/nvdriver/issues/1849),
both steps succeeded, but first open returned `-ENOENT` after requesting
the two R580 images on a system with only `620.85.02` firmware installed.

The [RTX A2000 12GB (GA106GL) field report, #1344](https://github.com/nvdriver/nvdriver/issues/1344)
observed a successful R580.178.04 boot, NVML telemetry and CUDA smoke test on
commit `5ce53c3f`, even though R620 firmware was staged and `gsp_abi=620` was
requested. The [boot path](../src/nvidia/kernel/ga10x_gsp.rs) explains that
selection. A Cargo test aborted and guest validation was unavailable. The
report does not establish full validation, R620 or graphics support.

## Install published archives

The [nvdriver-firmware releases](https://github.com/nvdriver/nvdriver-firmware/releases)
already extract official NVIDIA installers and publish archives, checksums,
manifests and redistribution notices. Download the desired versions and
architecture, verify each archive against its published SHA-256 checksum,
and extract each archive into a separate directory.

The installer uses the Python 3.9+ standard library. Stage multiple releases
into a package root:

```sh
python3 tools/install_gsp_firmware.py \
    --destdir package-root extracted-580.178.04 extracted-620.70.06
```

The installer verifies every selected image and license against the archive
manifest, then verifies the actual staged bytes before replacing installed files.
Each accepted archive must contain both `gsp_tu10x.bin` and `gsp_ga10x.bin`.
An incomplete archive is rejected before creating any installed files, including
during a same-release reinstall. The archive producer's `ready` status alone
does not establish this complete GSP image set. The installer copies images unchanged into
`usr/lib/firmware/nvdriver/<version>/`, installs notices under
`usr/share/licenses/nvdriver-firmware/<version>/`, and retains the manifest
under `usr/share/nvdriver/firmware/<version>/`.

Installed images are regular files with no dependency on the extraction
directory or nvidia-utils-owned paths. Adding or reinstalling a release
preserves other releases. Package maintainers can include the staged tree
in a standalone firmware package or nvdriver-git.

All host publishers, in either workflow below, must publish each complete,
verified image by same-directory atomic replacement. Write, verify and close a
temporary file in the target directory, then atomically replace the destination;
do not truncate or rewrite a published image in place. A deployment tool that
cannot guarantee this must invoke the host installer instead of copying into
active image files. The host lock and markers do not block kernel firmware
requests, so this requirement also applies to coordinated publishers.

Staging and host deployment are separate operations: the staging root's lock
does not protect a later copy into the host store. A package manager that deploys
the staged tree without the host installer protocol must prevent concurrent
host firmware publishers and all automatic or manual initramfs builds for the
entire package transaction. Finish the transaction successfully before starting
an image build; repair or complete an interrupted deployment first. Configure
automatic image builds as post-transaction hooks and apply the same ordering to
manual builds.

A publisher that needs to coexist with initramfs builds must preserve the
existing host `.install.lock` inode and take its exclusive lock before host
staging or publication. It must create host markers for every affected release
before the first replacement and clear them only after the complete verified
batch is published, leaving markers after interrupted publication. Replacing
the host lock or markers with copies from a staging tree does not implement this
protocol. Running the installer against the actual host with `--destdir /`
implements the protocol; only rebuild after it returns successfully.

Concurrent installer invocations into the same firmware store wait for an
exclusive lock on the store's persistent `.install.lock` file. A new lock file
is created with mode 0600, subject to the process umask; an existing one must
be a regular file owned by the installing
user with no group or other permissions. The installer rejects unsafe locks
without changing their permissions and keeps the lock file across installs.
The lock covers staging and publication of images, licenses and manifests.
The Arch initramfs integration holds a shared lock on the same file until the
build process exits, so an installer cannot replace files while they are copied
into an image.

Immediately before publishing, the installer creates a private
`.install-incomplete` marker in each release directory being installed. It
removes markers after all images, licenses and manifests in that invocation
have been published. If marker preparation fails before publication starts,
the installer removes only markers newly created by that invocation; existing
markers from earlier interrupted installs remain. A failed or interrupted
publication leaves the affected releases marked; the Arch integration refuses to build an image from
such a store. Reinstall each marked release successfully before rebuilding.
Installing a different release does not clear an earlier release's marker.
Forced termination, such as SIGKILL, cannot run the cleanup handler and may
leave a marker even before the first replacement. Treat it conservatively as
an interrupted install: successfully reinstall each marked release, then
rebuild the initramfs. The marker does not assert that a replacement occurred.
The marker and lock coordinate running processes and interrupted installs;
they do not make the set of files crash-atomic or guarantee durability across
power loss. After an interrupted update or a repair, rebuild the initramfs:
repairing the host store does not change an image that was built earlier.

The live kernel consumes one selected GSP image per request. Each staged image
is fully verified and closed before a same-directory `os.replace` publishes it,
so a concurrent request can read the previous complete image or the newly
verified complete image. It does not read the manifest, license or other GPU
family's image, and it does not participate in the installer's lock or marker
protocol. Those controls protect the initramfs builder's multi-file snapshot;
they are not a runtime release-commit barrier. A new installation interrupted
before publishing the selected image can still leave that image absent.

### Runtime trust requirements

Supported live deployment requires trusted administrators to control the entire
firmware search path and its contents, including the retained store. This also
applies to kernel-version-specific locations and any administrator-configured
`firmware_class.path` override in the [Linux firmware search order](https://docs.kernel.org/driver-api/firmware/fw_search_path.html).
Do not use a path that an untrusted local user can write. The privileged installer
rejects unsafe store paths; it does not repair unrelated firmware search paths
or prevent an administrator from changing permissions afterward.

The adapter uses the existing Linux firmware API and security policy. Install-time
and initramfs checks do not authenticate a publisher on each live request or
replace the host's control of its firmware sources. In particular, keeping a
trusted default store does not protect a writable higher-priority override.

## Install on the host

Root installations require root-controlled inputs and destination directories.
Before reading a manifest or file, the installer checks its ownership, write
permissions and complete parent path. It rejects non-root owners, writable
non-sticky directories, group/other-writable files and symbolic links.
Root-owned entries under a root-owned sticky directory remain protected
from replacement by other users.
The same checks cover existing destination directories. Missing directories
are created one component at a time with mode 0755, subject to the process umask.
The firmware store and each file's destination directory must also have no
group or other write permissions, even when sticky. Sticky ancestors such as
`/tmp` remain supported.
Non-root package staging keeps the ordinary ownership rules.

Download, verify and extract host-installation inputs in a new private root
directory. Changing ownership of an existing user-writable extraction tree
does not authenticate its prior contents. Run this example from a trusted
nvdriver checkout with Python 3, curl, sha256sum, GNU tar and zstd installed:

```sh
sudo bash -s -- "$PWD/tools/install_gsp_firmware.py" <<'ROOT'
set -euo pipefail
umask 077
nvdriver_installer=$1
firmware_stage=$(mktemp -d /root/nvdriver-firmware.XXXXXXXX)
trap 'rm -rf -- "$firmware_stage"' EXIT

version=580.178.04
asset="nvidia-linux-x86_64-${version}-firmware.tar.zst"
base="https://github.com/nvdriver/nvdriver-firmware/releases/download/linux-v${version}"
cd "$firmware_stage"
curl --fail --location --output "$asset" "$base/$asset"
curl --fail --location --output "$asset.sha256" "$base/$asset.sha256"
sha256sum --check "$asset.sha256"
mkdir extracted
tar --zstd --extract --file "$asset" --directory extracted \
    --no-same-owner --no-same-permissions
python3 "$nvdriver_installer" --destdir / "$firmware_stage/extracted"
ROOT
```

The installer itself must be trusted code. Packages can install it under
`/usr/share/nvdriver/tools/install_gsp_firmware.py`; use that absolute path
instead of the checkout path when invoking the root shell.

## Early boot

The Arch `51-nvdriver-firmware.conf` mkinitcpio drop-in adds the two GSP image
families from full-version release directories to `FILES`, supporting `.bin`,
`.bin.xz` and `.bin.zst`. It validates the store, its complete ancestor path,
release directories, files and persistent lock before adding any private files.
Privileged builds require root ownership; non-root staging builds accept the
effective user's ownership and root-owned ancestors. Symbolic links and
group/other-writable store paths are rejected, including sticky directories.
Root-owned sticky ancestors outside the store, such as `/tmp`, remain supported.
The lock must be owned by the effective user with no group or other permissions.
Unsafe paths, an absent or unsafe lock in a populated store, and incomplete
releases make the configuration fail, stopping mkinitcpio before it replaces
an output image. A trusted, entirely empty store without a lock is treated as
not yet initialized and leaves the existing stock-only configuration unchanged.
This covers interruption between the first store-directory creation and lock
creation; no private paths are enumerated or added in that case.
Keep the store under trusted administration: these checks establish filesystem
control, not independent authentication of a firmware publisher.

Rebuild the initramfs after installing or changing the private firmware set:

```sh
sudo install -Dm644 packaging/arch/51-nvdriver-firmware.conf \
    /etc/mkinitcpio.conf.d/51-nvdriver-firmware.conf
sudo mkinitcpio -P
```

Other initramfs builders should include the selected `nvdriver/<version>/`
directories when nvdriver loads before switching to the real root filesystem.

## Compatibility and tests

Firmware persistence lets userspace packages update without deleting retained
GSP images. Userspace compatibility continues to depend on the selected
RM/UVM profile and its implemented protocol coverage.

Run the offline regression:

```sh
python3 tests/offline/test_gsp_firmware_store.py
```

It runs the production C lookup against a file-backed firmware API fixture
and exercises the real installer and mkinitcpio drop-in. Cases cover both
image families, R580/R620 releases, missing-file fallback, error propagation,
580.196.07 selection, stock package replacement, integrity and coexistence.
The suite repeats with simulated root-owned installer paths and covers destination
permissions, missing-input errors and synchronized concurrent installations.
It also exercises the actual Bash drop-in, including source repetition, a shared
lock held through file copying, unsafe paths and interrupted-publication recovery.
The runtime fixture covers stock images supplied only by a helper and complete
individual images retained after an interrupted multi-file publication; the
initramfs reader rejects that incomplete set.
The Bash checks use the process's real effective UID; the real foreign-file-owner
case requires root and is skipped for non-root test runs.
The focused CI workflow also stages published 580.178.04 and 620.70.06
archives and compares installed bytes with the extracted originals.
