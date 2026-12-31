# Debian / Ubuntu DKMS Packaging (`nvdriver-dkms`)

Builds a local DKMS `.deb` package for `nvidia_rs`, `nvidia_rs_modeset`,
`nvidia_rs_drm`, and `nvidia_rs_peermem` on Debian/Ubuntu (`amd64` and `arm64`).

## Prerequisites

- Debian/Ubuntu packaging tools: `sudo apt install debhelper dh-dkms dpkg-dev`
  (Ubuntu 22.04 has no `dh-dkms` package; install `dkms` there instead)
- Kernel headers matching your target kernel: `sudo apt install linux-headers-$(uname -r)`
  The target kernel must have `CONFIG_DRM` enabled: the DKMS package expects
  `nvidia_rs_drm`, which Kbuild omits when DRM is disabled.
- The pinned Rust toolchain declared in `rust-toolchain.toml` (with the
  `x86_64-unknown-none` or `aarch64-unknown-none` target installed, plus
  `rust-src` on `arm64`) **available in `root`'s DKMS build environment**
  (system-wide `PATH` or `/root/.cargo` / `/root/.rustup`), because DKMS runs
  as `root` during `dpkg -i` and kernel-upgrade autoinstall.
- GPU firmware provisioned separately (`nvdriver-dkms` ships module sources
  for DKMS to build, not prebuilt modules): GSP blobs under
  `/lib/firmware/nvidia/` (e.g. `gsp_*.bin`) or
  extracted pre-GSP packs under `/lib/firmware/nvidia-rs/` (see
  [docs/INSTALL.md](../../docs/INSTALL.md)).
- Matching NVIDIA userspace libraries (`libcuda.so`, `nvidia-smi`, etc.)

## Build a local `.deb`

From the repository root, build in an isolated temporary directory so your
checkout and any existing `debian/` directory are never modified or deleted:

```sh
BUILD_DIR="$(mktemp -d)" && : "${BUILD_DIR:?mktemp -d failed}" &&
  mkdir -p "$BUILD_DIR/src" &&
  cp -a Makefile utils.mk version.mk Cargo.toml Cargo.lock rust-toolchain.toml dkms.conf install.sh src kernel-open tools "$BUILD_DIR/src/" &&
  cp -a packaging/debian "$BUILD_DIR/src/debian" &&
  (cd "$BUILD_DIR/src" && dpkg-buildpackage -b -us -uc)
```

Install the resulting package:

```sh
: "${BUILD_DIR:?BUILD_DIR is not set}" && sudo dpkg -i "$BUILD_DIR"/nvdriver-dkms_*.deb
sudo apt-get install -f   # if any DKMS/build dependencies are missing
```

Remove the temporary build directory afterwards:

```sh
: "${BUILD_DIR:?BUILD_DIR is not set}" && rm -rf "$BUILD_DIR"
```

## Safe defaults and Secure Boot

- By default `/etc/modprobe.d/nvdriver.conf` sets module options only and does
  **not** blacklist or disable stock `nvidia` (`AUTOLOAD=0`), and does not
  pin `uvm_sysfs_compat=1` (matching `install.sh`'s non-standalone default).
- This package installs `/usr/lib/udev/rules.d/70-nvdriver.rules` only (not
  `nvdriver-devnodes.service` or `tools/bind_dev_nodes.sh`); run
  `sudo bash tools/bind_dev_nodes.sh --bind` from the source checkout if you
  need `/dev/nvidia*` bind mounts.
- If UEFI Secure Boot is enabled, configure DKMS MOK signing in
  `/etc/dkms/framework.conf` (and enroll the key via `mokutil --import`) before
  loading the built modules. See [docs/INSTALL.md](../../docs/INSTALL.md).

## Migrating from `./install.sh` (do not mix install methods)

- Do **not** mix `./install.sh` / `./uninstall.sh` with `nvdriver-dkms`: both
  write modules to `/lib/modules/<ver>/updates/nvdriver` and manage
  `/etc/modprobe.d/nvdriver.conf`.
- If this host was previously installed with `./install.sh` (especially with
  `AUTOLOAD=1`), run `./uninstall.sh` first **and** rebuild the initramfs
  (`sudo update-initramfs -u`) if your distribution embeds `modprobe.d` in the
  initramfs, before installing `nvdriver-dkms`, so stale autoload entries,
  initramfs blacklists, or shadowing `/etc/udev/rules.d/70-nvdriver.rules`
  files cannot interfere.
- Remove a DKMS package install with `sudo apt remove nvdriver-dkms`, not
  `./uninstall.sh`.

## Uninstall

```sh
sudo apt remove nvdriver-dkms
```

If you opted into standalone autoloading or added a stock `nvidia` blacklist
(under `/etc/modules-load.d/` or `/etc/modprobe.d/`), remove those
operator-created files and rebuild the initramfs (`sudo update-initramfs -u`)
before relying on stock NVIDIA at boot.
