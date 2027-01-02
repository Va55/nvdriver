# Installation Guide (`nvdriver` / `nvidia_rs.ko`)

This step-by-step guide walks through building, installing, verifying, and (if needed) uninstalling `nvdriver` on the most common Linux distributions.

> **Before you start:** `nvdriver` is a Linux **kernel driver** replacement. You still need the standard NVIDIA **userspace** libraries (`libcuda.so`, `nvidia-smi`, etc. — 580.178.04 is the primary verified baseline) installed from your distribution. Check [PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md) to confirm your GPU's current support status before installing on a primary desktop machine.

---

## Step 1 — Install Build Prerequisites (Choose Your Distro)

### Ubuntu / Debian / Pop!\_OS / Linux Mint

```sh
sudo apt update
sudo apt install -y \
  build-essential git curl python3 binutils kmod zstd mokutil \
  linux-headers-"$(uname -r)"
```

*(If your kernel was built with Clang/LLVM, also install `clang lld llvm`.)*

### Arch Linux / CachyOS / EndeavourOS / Manjaro

```sh
sudo pacman -Syu --needed \
  base-devel git curl python binutils kmod zstd mokutil \
  linux-headers
```

*(Replace `linux-headers` with the headers package matching your running kernel — for example `linux-cachyos-headers`, `linux-zen-headers`, or `linux-lts-headers`.)*

### Fedora / Nobara / RHEL-family

```sh
sudo dnf install -y \
  gcc make git curl python3 binutils kmod zstd mokutil openssl \
  kernel-devel-"$(uname -r)" kernel-headers
```

`tools/validate_all.sh --offline` also runs the host sanitizer fixtures, so the
sanitizer runtimes must be present even when the kernel build succeeds without
them. Install the package that matches the compiler's libasan soname: on
Fedora/Nobara and Arch that is `libasan`/`libubsan` (gcc 14+, providing
`libasan.so.8`), on Ubuntu/Debian `libasan8`/`libubsan1` (Ubuntu 22.04's GCC 11
uses `libasan6`/`libubsan6` and reports `libasan.so.6`). A version mismatch
leaves the same failure: without a matching runtime the `test_file_cleanup` step
stops with `libasan.so.8: cannot open shared object file`.

On Fedora/Nobara, running the QEMU EDU and sandboxed offline steps in
`tools/validate_all.sh --offline` also requires `glibc-static` (otherwise
`guest_build` fails linking `rmapi_user_test` with `cannot find -lc`),
`busybox`, `qemu-system-x86-core`, and `bubblewrap`.

On Debian/Ubuntu the same steps need `qemu-system-x86`, `busybox-static` and
`bubblewrap`. Debian 12 also needs `libdrm-dev`, because its kernel headers
package leaves out `drm/drm.h`.

On x86-64, RHEL 9 and its rebuilds can run the offline check too (checked on
Rocky Linux 9, not on RHEL itself), with four differences from Fedora:

- The tools need Python 3.10 or newer and the default `python3` is 3.9: install
  `python3.12`
- `glibc-static` is in the CRB repository and `busybox` in EPEL
- The QEMU package is `qemu-kvm`, and its program is `/usr/libexec/qemu-kvm`
- The scripts call `python3` and `qemu-system-x86_64`, so put both names first
  in `PATH`

Enable the two repositories on Rocky Linux:

```sh
sudo dnf install -y epel-release dnf-plugins-core
sudo dnf config-manager --set-enabled crb
```

Or on RHEL 9:

```sh
sudo subscription-manager repos --enable "codeready-builder-for-rhel-9-$(arch)-rpms"
sudo dnf install -y https://dl.fedoraproject.org/pub/epel/epel-release-latest-9.noarch.rpm
```

Then on either one:

```sh
sudo dnf install -y \
  python3.12 libasan libubsan glibc-static busybox qemu-kvm bubblewrap
mkdir -p ~/nvdriver-bin
ln -s /usr/bin/python3.12 ~/nvdriver-bin/python3
ln -s /usr/libexec/qemu-kvm ~/nvdriver-bin/qemu-system-x86_64
```

After Step 2, run the check from the repository root:

```sh
PATH=~/nvdriver-bin:$PATH bash tools/validate_all.sh --offline
```

With binutils 2.35 (RHEL 9), two duplicate-section-name cases of
`test_kernel_module_gate` fail. That is a known failure, not a setup error.

On every distribution, the QEMU steps use KVM and need read/write access to
`/dev/kvm` (for example through the `kvm` group). On a machine without it, set
`NV_RS_VM_ACCEL=tcg` for the check to use software emulation, which is slower.

Both KVM and TCG need a non-empty kernel image matching the guest module build.
The initramfs builder tries `/usr/lib/modules/${KERNEL_UNAME:-$(uname -r)}/vmlinuz`
and then `/boot/vmlinuz-${KERNEL_UNAME:-$(uname -r)}`. If neither is readable and
you cannot read the latter with `sudo -n cat`, set `NV_RS_VMLINUZ` to the path of
a readable matching image before running the check.

### NixOS

NixOS does not populate `/lib/modules/$(uname -r)/build` or writable `/lib/modules` / `/etc/modprobe.d` paths like conventional FHS distributions. Enter a build shell that includes the matching kernel development tree (replace `linuxPackages` with your configured `boot.kernelPackages` attribute, e.g. `linuxPackages_latest`):

```sh
nix-shell -p gnumake gcc binutils kmod zstd pahole python3 git curl rustup linuxPackages.kernel.dev
```

(`pahole` is required by `gen-btf.sh` on kernels built with `CONFIG_DEBUG_INFO_BTF=y`, which is enabled by default in NixOS `linuxPackages`.)

Continue through Step 2 to clone the repository and install the Rust toolchain, then follow the **NixOS build & install** instructions in Step 4 instead of `./install.sh`.

---

## Step 2 — Install Rust (`rustup`)

`nvdriver` uses a pinned Rust toolchain specified in `rust-toolchain.toml` (currently `1.100.0` with the bare-metal `x86_64-unknown-none` target; `aarch64-unknown-none` for ARM64). Installing via `rustup` downloads the exact version automatically when you enter the repository:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
```

Clone the repository and verify Rust resolves the pinned toolchain:

```sh
git clone https://github.com/nvdriver/nvdriver.git
cd nvdriver
rustc --version
rustup target list --installed
```

You should see `x86_64-unknown-none` listed on x86\_64 hosts (if not, run `rustup target add x86_64-unknown-none`). On ARM64 (`aarch64`) hosts, install the bare-metal ARM64 target as well:

```sh
rustup target add aarch64-unknown-none
```

---

## Step 3 — Check Secure Boot (If Enabled)

Make sure `mokutil` is installed (Step 1), then check whether UEFI Secure Boot is turned on:

```sh
mokutil --sb-state
```

> **Important:** Require a working `mokutil --sb-state` before running `./install.sh`. If `mokutil` is missing or fails, **stop and install `mokutil` first** — `./install.sh` relies on `mokutil` to detect Secure Boot and treats a failed check as Secure Boot disabled (skipping signing, so the kernel will reject the unsigned modules).

- **If Secure Boot is disabled:** skip to Step 4.
- **If Secure Boot is enabled:** Linux refuses to load unsigned kernel modules. `./install.sh` automatically signs `nvidia_rs.ko` using your Machine Owner Key (MOK) at `/var/lib/shim-signed/mok/MOK.{priv,der}` (or custom `MOK_PRIV` / `MOK_DER` paths). If you do not have an enrolled MOK yet:
  - **Ubuntu / Debian:**
    ```sh
    sudo update-secureboot-policy --new-key
    sudo mokutil --import /var/lib/shim-signed/mok/MOK.der
    ```
  - **Fedora / RHEL / Arch / other distros (portable OpenSSL key):**
    Keep the private key protected under `/root/mok`, and store the public `.der` certificate in a user-readable directory (such as `/etc/nvdriver`) so `./install.sh`'s non-root `mokutil --test-key` enrollment check can read it:
    ```sh
    sudo install -d -m 700 /root/mok
    sudo install -d -m 755 /etc/nvdriver
    sudo openssl req -new -x509 -newkey rsa:2048 \
      -keyout /root/mok/MOK.priv -outform DER -out /etc/nvdriver/MOK.der \
      -nodes -days 36500 -subj "/CN=nvdriver MOK/"
    sudo chmod 600 /root/mok/MOK.priv
    sudo chmod 644 /etc/nvdriver/MOK.der
    sudo mokutil --import /etc/nvdriver/MOK.der
    ```
    Then pass those key paths when installing in Step 4:
    ```sh
    MOK_PRIV=/root/mok/MOK.priv MOK_DER=/etc/nvdriver/MOK.der ./install.sh
    ```
  - **NixOS:** sign modules through your NixOS Secure Boot setup (for example Lanzaboote / `sbctl`) or configure kernel module signing in your NixOS kernel build.

  Reboot, choose **Enroll MOK** in the blue MokManager screen, and then continue to Step 4.

---

## Step 4 — Build & Install

### Read-only installation preflight

Before building or replacing a working driver, run:

```sh
python3 tools/install_preflight.py
```

The JSON report distinguishes unreadable or missing prepared kernel files,
a mismatched kernel release, module-version/signature settings, compiler
availability, Secure Boot state, PCI device ownership and visible firmware
files across the base, updates and target-release firmware roots, including
the private nvdriver store. Explicit RUSTC overrides are checked as a single
executable pathname, matching the build, without running the compiler. Malformed or duplicate reported boolean flags are unverified, with no raw assignment values disclosed. Disagreements between readable `.config` and `include/config/auto.conf` are also reported as unverified. The report distinguishes parsed, missing, inaccessible and undecodable configuration files. Source-only values are identified separately; an undecodable prepared configuration cannot confirm them. It performs no build, signing, GPU access or system modification.
For a different prepared kernel tree, use `--kernel-release` and
`--kernel-output`; otherwise the tool follows the build's environment
overrides. Missing information is explicitly reported; this is advisory
diagnostics, not an installation gate or proof of driver compatibility.
The report does not explicitly collect hostnames, GPU UUIDs or absolute user
paths. Kernel release strings (`running_kernel`, `target_kernel` and
`kernel_build.configured_release`) are reported verbatim and may contain a
hostname or other identifying build label. Review these fields and the rest
of the report before sharing.

#### Pop!\_OS / `linux-system76` graphics modes

On systems managed by `system76-power`, **integrated** graphics mode can
remove the NVIDIA dGPU from the PCI bus entirely. Before interpreting an empty
`pci.nvidia_functions` list, check `pci.identification_complete` and any
incomplete-enumeration warning: an unreadable PCI vendor can hide a device
without producing a stock-ownership warning. If enumeration is complete, an
empty list means there is no visible NVIDIA device to test, not that replacement
is safe.

Check the current graphics mode:

```sh
system76-power graphics
```

If it is `integrated`, switch to a mode that exposes the dGPU, such as
`hybrid` or `compute`, and reboot only if the change succeeds:

```sh
sudo system76-power graphics hybrid && sudo reboot
```

Mode changes rebuild the initramfs and require a reboot; they are not a hot
switch. After reboot, use `lspci -nnk` and rerun the preflight. In hybrid
mode, if the stock driver owns the GPU, the expected warning is
`Stock NVIDIA owns PCI functions; assess active desktop/workloads before replacement`.
Do not replace an active driver without planning for loss of the desktop and
a recovery path. PCI visibility alone does not establish driver compatibility.

`/etc/modprobe.d/system76-power.conf` is generated and rewritten on graphics
mode changes. Do not edit it or add your own stock NVIDIA options or
blacklist lines there; let `system76-power` manage it. In integrated mode its
`alias ... off` entries can make stock `modprobe nvidia*` requests resolve to
`off`, which is easy to misread. These aliases do not apply to `nvidia_rs`.

### Option A: One-command install (recommended)

```sh
./install.sh
```

What `./install.sh` does automatically:
1. Builds `nvidia_rs.ko` (plus `nvidia_rs_drm.ko`, `nvidia_rs_modeset.ko`, `nvidia_rs_peermem.ko`, and the optional UVM/modeset compatibility bridges) and runs the static kernel-hygiene audit (`tools/check_kernel_module.py`).
2. Signs the modules if Secure Boot is enabled.
3. Extracts pre-GSP firmware packs (`gv100.fw`, `gp100.fw`, `gp10x.fw`, `gm20x.fw`) from your installed 580.178.04 `nv-kernel.o_binary` (checking both `/usr/src/nvidia-srv-580.178.04/` and `/usr/src/nvidia-580.178.04/`) and copies GSP firmware blobs (`gsp_*.bin`) to `/lib/firmware/nvidia/`.
4. Installs the kernel modules into `/lib/modules/$(uname -r)/updates/nvdriver`, writes `/etc/modprobe.d/nvdriver.conf` with the module options (blacklisting `nouveau` and stock `nvidia*` with `install nvidia /bin/false` only under `AUTOLOAD=1`), configures udev rules + `nvdriver-devnodes.service` (Docker/Podman CDI-compatible bind mounts), and loads `nvidia_rs`.
   The boot binder is armed when `nvidia_rs` is expected to load at boot: with `AUTOLOAD=1`, or with `CONFIGURE_MODPROBE=0` (module loading managed outside the installer). Trial mode leaves it installed but disabled, and a rerun with `BIND_DEV_NODES=0` disables a unit an earlier run enabled, because nothing would create the control node at boot and the unit would wait 60 s before failing.
   Autoloading at boot is opt-in (`AUTOLOAD=1`). By default the installer loads the modules for the current boot only and writes no blacklist. Before rebooting into stock `nvidia`, check for manual overrides and a stale initramfs (Step 5).

#### Loading modeset and DRM on headless hosts

`./install.sh` installs `nvidia_rs_modeset.ko` and `nvidia_rs_drm.ko` when their
build outputs exist (the DRM module requires kernel `CONFIG_DRM`). Loading them
is a separate choice: `LOAD_DESKTOP_KMS` defaults to `STANDALONE_DESKTOP` (`1`),
except when the installer sees NVIDIA PCI 3D controllers and no NVIDIA VGA
controller, as on a headless V100-only host. In that case it defaults to `0`.
Set `LOAD_DESKTOP_KMS=1` explicitly to have the installer load the available
modules during the current run.

For boot-time loading, `CONFIGURE_MODPROBE=1` (the default) and `AUTOLOAD=1`
write `/etc/modules-load.d/nvdriver.conf`. The file lists each of the two modules
only if `LOAD_DESKTOP_KMS=1` and its `.ko` exists. With `AUTOLOAD=0`, the installer
removes its boot list but can still load the modules during the current run.
With `CONFIGURE_MODPROBE=0`, it leaves existing boot policy alone, even if
`AUTOLOAD=1`. A manual `modprobe` loads modules for the running boot only;
if you manage loading yourself, check your boot configuration separately.

#### Common `./install.sh` options

| Environment Variable | Example | When to use |
|---|---|---|
| `AUTOLOAD=1` | `AUTOLOAD=1 ./install.sh` | Run `nvidia_rs` as the machine's only display driver: blacklist stock `nvidia*`, point `char-major-195-*` at `nvidia_rs`, and autoload it from `/etc/modules-load.d/nvdriver.conf`. Off by default, because a reboot after a failed bring-up then comes back black: `nvidia_rs_drm` has no fbdev and the blacklist keeps stock out. |
| `BUILD_BRIDGES=0` | `BUILD_BRIDGES=0 ./install.sh` | Skip building the stock `nvidia-uvm.ko` / `nvidia-modeset.ko` bridge modules (use `nvidia_rs.ko`'s built-in UVM instead — useful if stock kernel modules aren't installed or have a different ABI). |
| `SKIP_VOLTA_FOREVER=1` | `SKIP_VOLTA_FOREVER=1 ./install.sh` | Skip automatic `volta-forever` installation on Volta (V100) GPUs. |
| `MODPROBE_ARGS=...` | `MODPROBE_ARGS="pci_target=* runtime_engines=1 v100_hbm_ndiv=0" ./install.sh` | Pass options to the immediate `modprobe nvidia_rs` load. With the default `CONFIGURE_MODPROBE=1`, the installer also saves them in `/etc/modprobe.d/nvdriver.conf`. Set `CONFIGURE_MODPROBE=0` to leave modprobe configuration untouched. If the initramfs includes the configuration, rebuild it before rebooting (Step 5). |
| `LLVM=1` | `LLVM=1 make modules` | Required if your distro kernel (such as some Arch/CachyOS kernels) was built with Clang/LLVM. |

Concurrent installs serialize their configuration writes through `/run/lock/nvdriver-policy.lock`; if an install was killed mid-way, remove that directory before the next run.

#### Side-by-side installation (experimental)

For a dedicated test GPU while retaining stock NVIDIA on another GPU, use
`BIND_DEV_NODES=0 CONFIGURE_MODPROBE=0 UNLOAD_STOCK=0` and select only the
test GPU with `MODPROBE_ARGS="runtime_engines=1 pci_target=<PCI-BDF>"`.
Use a real PCI BDF in place of the placeholder. `pci_target` only selects a
probe candidate; it does not transfer a device already owned by stock NVIDIA.
Before proceeding, use a dedicated idle test GPU whose ownership has been
safely prepared independently, preferably in an isolated VFIO guest. Do not
unbind the active desktop GPU or a GPU with live clients. Check the target's
`/sys/bus/pci/devices/<PCI-BDF>/driver` link before installation; after installation,
verify that it points to `nvidia_rs`. A single explicit BDF in coexistence mode
is now checked after module loading; module `srcversion` alone is not evidence
of target binding. The namespace launcher does not transfer ownership.
Shared stock device-node
aliases are not published by default in this mode (`PUBLISH_CHAR_ALIASES=0`),
but nvdriver node permissions are still configured. Permission-only udev
rules must reload successfully before teardown; stale rules are not accepted. A refused reload restores the prior managed file (or removes the newly created file) and reports any rollback failure. Module loading and exact-target verification share the same literal whitespace-separated arguments; the last explicit single-BDF assignment is checked, including double-quoted values. An explicit
`PUBLISH_CHAR_ALIASES=1` retains the legacy alias behavior if appropriate.
The installer does not stop stock persistence or detach unrelated standard
NVIDIA device-node mounts in this mode. It can still reload the nvdriver
module and detach its own live mounts. If nvdriver is already loaded and
the systemd persistence service is active, coexistence installation stops
before teardown because daemon ownership is not established by the installer.
Prepare an independently idle test environment and resolve that ownership
first; the installer does not stop a stock-owned daemon automatically. This does not guarantee simultaneous
stock and nvdriver CUDA userspace compatibility; use the existing isolated
device-node/userspace approach (`tools/rmapi_namespace_launcher.py`) for testing, and check for stale configuration
from a previous full-replacement installation before proceeding.

### Option B: Build-only / Safe Offline Verification (Does Not Touch Your Running GPU)

If you want to verify the build first without loading anything on your host:

```sh
cargo test --workspace --lib
make modules
```

*(Use `--lib` on a fresh clone — some integration tests under `src/nvidia/tests/` read untracked local 580.178.04 analysis files.)*

### Option C: NixOS Build & Persistent Configuration

After cloning the repository and installing Rust in Step 2 (inside the `nix-shell` from Step 1), resolve both the kernel dev tree (`KDEV`) and its module version (`KVER`) directly from your system's configured `config.boot.kernelPackages.kernel` (so the build never mismatches a flake input or a newly configured kernel vs `uname -r`):

```sh
# Flake-based NixOS (adjust flake path/host if your config lives outside /etc/nixos):
HOST="$(hostname)"
KDEV="$(nix build --no-link --print-out-paths "/etc/nixos#nixosConfigurations.${HOST}.config.boot.kernelPackages.kernel.dev")"
KVER="$(nix eval --raw "/etc/nixos#nixosConfigurations.${HOST}.config.boot.kernelPackages.kernel.modDirVersion")"
KERNEL_SOURCES="$KDEV/lib/modules/$KVER/build" make modules

# Channel / non-flake configuration.nix:
# KDEV="$(nix-build '<nixpkgs/nixos>' -A config.boot.kernelPackages.kernel.dev --no-out-link)"
# KVER="$(nix-instantiate --eval --raw '<nixpkgs/nixos>' -A config.boot.kernelPackages.kernel.modDirVersion)"
# KERNEL_SOURCES="$KDEV/lib/modules/$KVER/build" make modules
```

For quick non-persistent testing, load `kernel-open/nvidia_rs.ko` interactively with `sudo insmod` — make sure `KVER` matches your currently running kernel (`uname -r`), or reboot into the configured kernel first before loading the module.

Because `./install.sh` assumes writable FHS paths, persist the modules on NixOS by packaging them into a derivation and adding it to `boot.extraModulePackages` and `boot.kernelModules` (required because `nvidia_rs` omits a PCI modalias table). Because Nix builds run in a network-isolated sandbox (so `rustup` cannot download toolchains at build time), add `oxalica/rust-overlay` to `nixpkgs.overlays` (e.g. via your flake's `rust-overlay` input) and supply the pinned Rust toolchain from `rust-toolchain.toml` (`1.100.0` with `x86_64-unknown-none`, or `aarch64-unknown-none` on ARM64) in `nativeBuildInputs`.

For **pre-GSP GPUs (Maxwell / Pascal / Volta)**, extract the firmware packs (`gm20x.fw`, `gp100.fw`, `gp10x.fw`, `gv100.fw`) from the matching NVIDIA `580.178.04` `nv-kernel.o_binary` (which passes the script's built-in SHA-256 check). Because NixOS does not populate `/usr/src/nvidia-580.178.04/`, extract the official `580.178.04` `.run` installer (or point at your local extracted `580.178.04` tree) and pass `--rm-object`:

```sh
sh NVIDIA-Linux-x86_64-580.178.04.run --extract-only
python3 tools/extract_gv100_firmware.py --family all \
  --rm-object ./NVIDIA-Linux-x86_64-580.178.04/kernel/nvidia/nv-kernel.o_binary
# Produces target/firmware/nvidia-rs/580.178.04/*.fw
```

Then expose the kernel module (and, optionally for pre-GSP GPUs only, the versioned firmware directory) in your NixOS module (`configuration.nix`):

```nix
# In your NixOS module (pass `rust-overlay` and `nvdriver-src` via `specialArgs` / flake inputs;
# pass `nvdriver-fw` ONLY on pre-GSP Maxwell/Pascal/Volta GPUs after extracting firmware above,
# or omit it on GSP-RM Turing+ GPUs):
args@{ config, pkgs, lib, rust-overlay, nvdriver-src, ... }:
let
  kernel = config.boot.kernelPackages.kernel;
  # Read optional `nvdriver-fw` from `args` (`specialArgs`) / `_module.args` rather than a
  # formal `? null` parameter, because NixOS's `applyModuleArgs` treats declared formal
  # arguments as required.
  nvdriverFw = args.nvdriver-fw or config._module.args.nvdriver-fw or null;
  rustTarget = if pkgs.stdenv.hostPlatform.isAarch64 then "aarch64-unknown-none" else "x86_64-unknown-none";
  rustToolchain = pkgs.rust-bin.stable."1.100.0".minimal.override {
    targets = [ rustTarget ];
  };
  nvdriver = pkgs.stdenv.mkDerivation {
    pname = "nvdriver";
    version = "0.1.0";
    src = nvdriver-src; # flake input (or /path/to/nvdriver for non-flake / --impure rebuilds)
    nativeBuildInputs = kernel.moduleBuildDependencies ++ [ pkgs.python3 rustToolchain ];
    buildPhase = ''
      make modules KERNEL_SOURCES=${kernel.dev}/lib/modules/${kernel.modDirVersion}/build
    '';
    installPhase = ''
      mkdir -p $out/lib/modules/${kernel.modDirVersion}/extra
      cp kernel-open/nvidia_rs*.ko $out/lib/modules/${kernel.modDirVersion}/extra/
    '';
  };
  # Pre-GSP GPUs (Maxwell/Pascal/Volta) only; preserves nvidia-rs/580.178.04/*.fw.
  # Lazy evaluation skips this derivation when `nvdriverFw` is null (GSP-RM hosts).
  nvdriverFirmware = pkgs.runCommand "nvdriver-firmware" {} ''
    mkdir -p $out/lib/firmware/nvidia-rs
    cp -r ${nvdriverFw}/. $out/lib/firmware/nvidia-rs/
  '';
in {
  nixpkgs.overlays = [ rust-overlay.overlays.default ];
  boot.extraModulePackages = [ nvdriver ];
  boot.kernelModules = [ "nvidia_rs" ];
  hardware.firmware = lib.optional (nvdriverFw != null) nvdriverFirmware;
  boot.blacklistedKernelModules = [ "nouveau" "nvidia" "nvidia_uvm" "nvidia_modeset" "nvidia_drm" ];
}
```

- **Flake-based NixOS (pure evaluation):** declare `nvdriver-src` (`flake = false;`) — and, for pre-GSP GPUs, `nvdriver-fw` (`url = "path:/path/to/nvdriver/target/firmware/nvidia-rs"; flake = false;`) — as flake inputs and pass them via `specialArgs`. Alternatively, if you substitute absolute host paths directly in `src` / `nvdriver-fw`, pass `--impure` when rebuilding (`sudo nixos-rebuild switch --impure`).
- **Channel / non-flake `/etc/nixos/configuration.nix`:** absolute host paths (`/path/to/nvdriver` and `/path/to/nvdriver/target/firmware/nvidia-rs`) evaluate directly without `--impure` (replace `rust-overlay.overlays.default` with `import /path/to/rust-overlay` if not using a flake).

---

## Step 5 — Rebuild Initramfs, Reboot & Verify

The steps here depend on which mode the installer ran in, because only `AUTOLOAD=1` makes `nvidia_rs` load at boot.

### Opt-in mode (`AUTOLOAD=1`)

If your distribution embeds `nvidia.ko` (or `nouveau`) in the initramfs, **rebuild the initramfs before rebooting** so `/etc/modprobe.d/nvdriver.conf` takes effect during early boot and stock `nvidia` cannot claim the GPU first:

- **Ubuntu / Debian / Pop!\_OS / Linux Mint:**
  ```sh
  sudo update-initramfs -u
  ```
- **Fedora / Nobara / RHEL-family** (see also `contrib/rhel-5.14-boot/` for RHEL-specific notes):
  ```sh
  sudo dracut --force --regenerate-all
  ```
- **Arch Linux / CachyOS / EndeavourOS / Manjaro:**
  ```sh
  sudo mkinitcpio -P
  # (Or `sudo dracut-rebuild` / `sudo booster build` if your install uses dracut or booster.)
  ```

If stock `nvidia.ko` previously initialized your GPU during the current boot, **reboot once** after rebuilding the initramfs so `nvidia_rs.ko` claims the GPU cleanly from cold boot (stock `nvidia.ko` leaves some GPUs in a state that prevents clean handoff without a reboot).

### Trial mode (`AUTOLOAD=0`, the default)

By default the installer loads `nvidia_rs` for the current boot only. If you previously enabled `AUTOLOAD=1`, choose one way to undo it:

- **Rerun the installer:** use `CONFIGURE_MODPROBE=1 AUTOLOAD=0 ./install.sh` with your other required install options, including `MOK_PRIV` and `MOK_DER` if you use custom Secure Boot keys (Step 3). This removes `/etc/modules-load.d/nvdriver.conf` and rewrites `/etc/modprobe.d/nvdriver.conf` without the stock blacklist.
- **Without rebuilding or signing:** if the installer fails or you cannot run it, remove the installer-created `/etc/modules-load.d/nvdriver.conf` first, then `/etc/modprobe.d/nvdriver.conf`. If you customized either file, remove only nvdriver's autoload entries, blacklists, `install` overrides and `alias char-major-195-* nvidia_rs`. On systemd hosts, disable each installed nvdriver unit for the next boot with `sudo systemctl disable nvdriver-devnodes.service` and `sudo systemctl disable nvdriver-tune.service`.

Check the result before rebooting. Both searches should find no matches. Investigate any read errors:

```sh
if [ -f /etc/modules-load.d/nvdriver.conf ]; then
  grep -E '^[[:space:]]*nvidia_rs' /etc/modules-load.d/nvdriver.conf
fi
if [ -f /etc/modprobe.d/nvdriver.conf ]; then
  grep -E '^[[:space:]]*((blacklist|install)[[:space:]]+nvidia|alias[[:space:]]+char-major-195-.*[[:space:]]+nvidia_rs)' /etc/modprobe.d/nvdriver.conf
fi
```

**Before rebooting into the stock driver:**

- Undo any manual blacklists, `install` overrides and `nvidia_rs` autoload entries. With `CONFIGURE_MODPROBE=0`, the installer leaves all modprobe and autoload files in place, including those from previous installs.
- If you created `/etc/modprobe.d/nvidia-blacklist.conf` in [Volta step 2](#volta-gv100-on-bare-metal), delete it. If the file already existed, remove only the two `install` lines you added. Neither `./install.sh` nor `./uninstall.sh` removes this file.
- If the initramfs contains **any** stock-driver blacklist, override or `nvidia_rs` autoload entry, **rebuild it after removing the overrides** using the command for your distribution above. This also applies to files you manage yourself with `CONFIGURE_MODPROBE=0`.

To run the trial again after that reboot, rerun `./install.sh`; to switch to boot-time autoloading, run `AUTOLOAD=1 ./install.sh` and follow the opt-in section above.

### Verify the running driver

After the opt-in reboot, or on the trial boot before it, confirm the driver is loaded and bound:

```sh
lsmod | grep nvidia_rs
dmesg | grep -i nvidia_rs | tail -n 30
# When stock nvidia.ko is unloaded, run NVML/CUDA clients via the namespace launcher
# (see Troubleshooting below; find your BDF with `lspci -D | grep -i nvidia`):
sudo python3 tools/rmapi_namespace_launcher.py \
  --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
  --bdf 0=0000:01:00.0 -- nvidia-smi
```

Check native Linux `hwmon` telemetry (works even without `nvidia-smi`):

```sh
for h in /sys/class/hwmon/hwmon*; do
  [ "$(cat "$h/name" 2>/dev/null)" = "nvdriver" ] && \
    echo "$h: temp=$(($(cat "$h/temp1_input")/1000))C gpc=$(cat "$h/gpc_clock_mhz")MHz mem=$(cat "$h/mem_clock_mhz")MHz"
done
```

---

## Volta (GV100) on bare metal

1. **Extract signed GV100 firmware** (`./install.sh` does this too when it finds the package) from your installed stock `580.178.04` package (auto-detects `/usr/src/nvidia-srv-580.178.04/` and `/usr/src/nvidia-580.178.04/`):
   ```sh
   sudo python3 tools/extract_gv100_firmware.py --out /lib/firmware/nvidia-rs/580.178.04/gv100.fw
   ```
   If the host has a different stock version installed (for example `580.196.07`), fetch the `580.178.04` object first. This unpacks one file from NVIDIA's installer without running or installing it, and verifies its digest:
   ```sh
   sh tools/fetch_580_kernel_object.sh
   sudo python3 tools/extract_gv100_firmware.py --rm-object target/stock-580.178.04/nv-kernel.o_binary --out /lib/firmware/nvidia-rs/580.178.04/gv100.fw
   ```
2. **Keep `nvidia-modprobe` from loading stock `nvidia.ko` over `nvidia_rs`** (plain `blacklist` is bypassed by explicit `modprobe nvidia`; boot clean so stock `nvidia.ko` does not touch the GPU first):
   ```text
   # /etc/modprobe.d/nvidia-blacklist.conf
   install nvidia /bin/false
   install nvidia_uvm /bin/false
   ```
   **To return to stock**, undo any earlier `AUTOLOAD=1` install as in [Step 5, trial mode](#trial-mode-autoload0-the-default). Keep your required options (including custom `MOK_PRIV` and `MOK_DER`) when running `CONFIGURE_MODPROBE=1 AUTOLOAD=0 ./install.sh`. If you cannot build or sign, follow the manual steps there to clear both `nvdriver.conf` files and disable the services.
   Then delete `/etc/modprobe.d/nvidia-blacklist.conf` if you created it here, or remove only the two lines you added. The installer leaves this file in place. If the initramfs contains any of these files or other stock-driver overrides, rebuild it before rebooting (Step 5).
3. **Load `nvidia_rs` with live runtime engines** (for example via `./install.sh` with `MODPROBE_ARGS="pci_target=* runtime_engines=1"`), and run unmodified `nvidia-smi` / CUDA workloads through `tools/rmapi_namespace_launcher.py` (which bind-mounts `/sys/module/nvidia_rs` -> `/sys/module/nvidia` so NVML sees `/sys/module/nvidia/initstate` == `live`).

---

## Tesla P100 (GP100)

**State:** `nvidia-smi` works. CUDA does not run yet: a program hangs or fails when it creates its CUDA context, because the driver does not start the card's context controllers (FECS and GPCCS). After such a program the card can stay blocked until a reboot. This was seen on the PCIe 16 GB board (`10de:15f8`). The work on it is in [issue 1649](https://github.com/nvdriver/nvdriver/issues/1649).

Install the driver as in Step 4 and run `nvidia-smi` as in [Step 5](#verify-the-running-driver). At this first open the kernel log (`dmesg | grep nvidia_rs`) can have these lines:

| Kernel log | Meaning | What to do |
| :--- | :--- | :--- |
| `GPU not started: its memory size cannot be measured` | The driver could not measure usable VRAM. One possible cause is that system firmware did not initialize the GPU. | For a Tesla P100, see [Starting a Tesla P100 that no firmware initialized](#starting-a-tesla-p100-that-no-firmware-initialized). For a GTX 960M (GM107M) with `4c470020 badf1201`, see [#2797](https://github.com/nvdriver/nvdriver/issues/2797). The Pascal cold-POST options do not apply to GM107M. |
| `pre-gsp firmware: nvidia-rs/580.178.04/gp100.fw failed; extract with ...` | The driver goes on without the firmware pack. The number at the end is `-2` when there is no such file, and `-22` when the file is not a usable pack. | Nothing for `nvidia-smi`. The next part has the commands for the pack. |
| `CUDA does not run on GP100 yet: ...` | Every P100 logs this. It is not a fault of your installation. | Nothing. |

**The firmware pack `gp100.fw`** is made from one file of NVIDIA's driver 580.178.04, `nv-kernel.o_binary`. `./install.sh` makes and installs it when it finds that version under `/usr/src`. With another version there it prints `WARN: pre-GSP firmware extraction (gp100) ... failed` or the same with `(all)`, and with none it prints nothing about it. By hand, from the root of this repository:

```sh
python3 tools/extract_gv100_firmware.py --family gp100
sudo install -D -m 0644 target/firmware/nvidia-rs/580.178.04/gp100.fw \
  /lib/firmware/nvidia-rs/580.178.04/gp100.fw
```

With another driver version installed, or none, get the file first and name it in the first command. The script downloads NVIDIA's installer, does not run it, and checks the file:

```sh
sh tools/fetch_580_kernel_object.sh
python3 tools/extract_gv100_firmware.py --family gp100 \
  --rm-object target/stock-580.178.04/nv-kernel.o_binary
```

If `target/firmware` or `target/stock-580.178.04` belongs to root, because an earlier command ran with `sudo`, these commands end with `Permission denied`. Put `sudo` before them.

The extractor prints `gp100.fw: 24 records` and the file's SHA-256. To compare the installed pack with what this version of the extractor makes, add `--check --out /lib/firmware/nvidia-rs/580.178.04/gp100.fw` to the same command. It writes nothing, and says `missing or stale` when they differ.

The driver asks for the pack when it starts the card. If it had already started the card when you installed the pack, close all programs that use the card and reboot.

With the pack installed, the first open also loads NVIDIA's signed ACR firmware into the card's PMU and starts it, and the driver does not reset the PMU afterwards. CUDA does not run with it either. Reboot before you load NVIDIA's driver again: that worked, and going back without a reboot was not tried.

**To unload the module**, unbind first every card that the driver enabled DMA for. The kernel log has `DMA ownership pins nvidia_rs` for each of them. Before that, close all programs that use any of these cards: unbinding does not wait for them and ends their work. While one of them is bound, `rmmod` fails with `Module nvidia_rs is in use`:

```sh
echo 0000:01:00.0 | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind   # repeat with the address of each such card
lsmod | grep '^nvidia_rs_'   # unload these first, if there are any
sudo rmmod nvidia_rs
```

---

## Troubleshooting

### `Failed to initialize NVML: GPU access blocked by the operating system`

Stock `libnvidia-ml.so` and `libcuda.so` check `/sys/module/nvidia/initstate == "live"` before opening `/dev/nvidia0`. When `nvidia_rs.ko` owns the major-195 nodes (`/dev/nvidiactl`, `/dev/nvidia0`), through the standard registration or `compat_chardev_major=1` (the Stage 1 desktop scripts), it presents `/sys/module/nvidia` itself as a link to `/sys/module/nvidia_rs`. Check with `cat /sys/module/nvidia/initstate` (prints `live`).

When it does not own those nodes, `/sys/module/nvidia` does not exist unless presented via a mount namespace:

1. Make sure `/etc/modprobe.d/nvdriver.conf` contains:
   ```text
   install nvidia /bin/false
   install nvidia_uvm /bin/false
   ```
   (A plain `blacklist nvidia` is bypassed by setuid `nvidia-modprobe`.)
2. Run your workload through `tools/rmapi_namespace_launcher.py`, passing your GPU node and PCI address (find your BDF with `lspci -D | grep -i nvidia`):
   ```sh
   sudo python3 tools/rmapi_namespace_launcher.py \
     --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 \
     --bdf 0=0000:01:00.0 -- nvidia-smi
   ```
   When `nvidia_rs_modeset` is loaded, the launcher also stages `/dev/nvidia-modeset` from `/dev/nvidia-rs-modeset` (override with `--modeset-node PATH`); libcuda's Vulkan path opens `/dev/nvidia-modeset`, so a `vulkaninfo` run needs that node (`--dry-run` prints a note when the node is absent). The binds are taken when the namespace starts: restart the launcher after reloading `nvidia_rs_modeset` (or `nvidia_rs`), otherwise the node inside the namespace is stale. A `--allow-no-gpu` (control-node-only) run does not present the modeset node.

### `cuInit` returns 999 (CUDA_ERROR_UNKNOWN) in a VFIO guest

If `nvidia-smi` works after a manual load (`AUTOLOAD=0`), follow the checks
for the UVM implementation CUDA uses. The default standalone install builds
the bridge (`BUILD_BRIDGES=1`) and binds `/dev/nvidia-uvm` to built-in UVM.

- **Built-in UVM** — skip the bridge check and see the device-node repair below.
- **Stock UVM** — check that both modules are loaded
  (`lsmod | grep -E '^nvidia_(rs_uvm_bridge|uvm) '`). If the bridge is missing,
  run `sudo modprobe nvidia_rs_uvm_bridge`. Loading the bridge does not load
  stock `nvidia_uvm`. If that module is missing, run `sudo modprobe nvidia_uvm`
  and verify it appears in `lsmod`. Use `ls -L -l /dev/nvidia-uvm` to check that
  the node has minor 0 and the major registered by stock `nvidia_uvm` for
  `nvidia-uvm` in `/proc/devices`.

In either case, check that `/dev/nvidia-uvm` exists and is readable and writable
by the account running CUDA. In the [CMP 70HX field report](https://github.com/nvdriver/nvdriver/issues/2669),
the CUDA smoke test passed after the bridge and device access were in place.

Stock `libcuda.so` probes `/sys/module/nvidia_uvm/initstate` during `cuInit`; when the access fails it
asks `nvidia-modprobe -u` to load stock UVM, and if that cannot load (the usual VFIO guest with stock
modules unloaded or masked) `cuInit` aborts with 999. When `nvidia_rs.ko` owns the major-195 nodes
(through the standard registration or `compat_chardev_major=1`), it presents
`/sys/module/nvidia_uvm` as a link to `/sys/module/nvidia_rs` so the probe sees `live` and uses the
built-in UVM. The link is a GPL-symbol opt-in: it exists only in a build with `NV_RS_GPL_SYSFS` defined.
The default build creates no link, whatever `uvm_sysfs_compat` is set to, so the probe above needs that
opt-in or stock `nvidia_uvm`. With the opt-in, `uvm_sysfs_compat` is on by default; load the module with
`uvm_sysfs_compat=0` to turn the link off on a host where stock `nvidia_uvm` owns that name. Check with `cat /sys/module/nvidia_uvm/initstate`
(prints `live`).

**Built-in UVM only.** The `/dev/nvidia-uvm` node must also reach nvdriver's UVM device
(`/dev/nvidia-rs-uvm`, `tools/bind_dev_nodes.sh` / `tools/vm/run_vfio_guest.py` bind it). A stale
stock `240:0` node left from a previous stock module load makes `cuInit` fail with 999 again even
with the sysfs link present; replace it with the bind mount or symlink to `/dev/nvidia-rs-uvm`. When
the UVM node has stock's kind of number (next section), `nvidia-modprobe` repairs a stale node itself.

**Stale `/dev/nvidia-modeset` node after a live swap.** After unloading stock `nvidia_modeset`
without rebooting, devtmpfs can keep stock's old `195:254` `/dev/nvidia-modeset` node even though
`nvidia_rs_modeset` registers misc `/dev/nvidia-rs-modeset` and logs
`registered /dev/nvidia-rs-modeset and /dev/nvidia-modeset`. Opening `/dev/nvidia-modeset` then
fails with `ENXIO`, and `vulkaninfo --summary` can hit `vkGetPhysicalDeviceDisplayPropertiesKHR`
`ERROR_UNKNOWN` and segfault in `libnvidia-eglcore.so.620.85.02` during `__cxa_finalize` (see
`#2167` for the `display_present=0` case). Bind-mount `/dev/nvidia-rs-modeset` onto
`/dev/nvidia-modeset` (or run through `tools/rmapi_namespace_launcher.py`, or reboot).

### `nvidia-smi` works but `cuInit(0)` returns 3 (CUDA_ERROR_NOT_INITIALIZED)

Working NVML telemetry does not establish that CUDA initialization or UVM works.
On current `master`, reproduce with the same `libcuda.so` and, for standalone
`nvidia_rs`, confirm that `/dev/nvidia-uvm` reaches the built-in UVM device as
described above. Record whether stock `nvidia_uvm` and the UVM bridge were loaded.

Run the CUDA probe without tracing first. Keep its result and the kernel log
from that attempt as the baseline. If the failure persists, repeat the probe
with `strace -f -e trace=openat,ioctl` and save the kernel log for that run
separately. As an unprivileged user, `strace -f` follows the setuid
`nvidia-modprobe` helper that CUDA can invoke during UVM setup, including on
the first start after boot. Tracing can prevent the helper from gaining root
privileges. A helper or device-open failure seen only under tracing may be
caused by the trace itself.

Include the loaded `libcuda.so` path and version, the firmware version from the
boot log, the commit, and the last failing RM or UVM operation, if known.
The return code alone cannot distinguish a
device-open failure from an RM or UVM initialization failure. In [#2447], the
`0xc639` allocation failure appeared in only one of three runs that returned 3,
and the tested revision predates the class support added in #1213.

[#2447]: https://github.com/nvdriver/nvdriver/issues/2447

### The UVM node's device number and mode

When `nvidia_rs` stands in for `nvidia_uvm` (the case above), `/dev/nvidia-rs-uvm` has stock's kind of number: minor 0
of a major that `/proc/devices` lists as `nvidia-uvm`. NVML and CUDA compare the two at every start and otherwise run
the setuid `nvidia-modprobe`. The first start after a boot still runs it, to make `/dev/nvidia-uvm-tools` (nvdriver does
not serve that node). With `uvm_sysfs_compat=0`, or when stock `nvidia` owns major 195, the node is a misc device.

- As with stock, `nvidia-modprobe` gives the UVM node to root with mode 0666, whatever `NVreg_DeviceFileUID`,
  `NVreg_DeviceFileGID`, `NVreg_DeviceFileMode`, your udev rules or `tools/dev_mode.sh` say. NVML and CUDA do the same
  themselves when they run as root. With the bind mount or the symlink it is the same node under both names.
- The node is in the udev subsystem `nvidia-rs-compat`, not in `misc`. After an update from an older nvdriver, run
  `tools/install_desktop_boot.sh` or `tools/dev_mode.sh on` again if you use them, and let your own rules for it
  match both: `SUBSYSTEM=="misc|nvidia-rs-compat"`. The same holds for the per-GPU nodes
  `/dev/nvidia-rs-rmapi-gpu<N>`; with older rules a set `NVreg_DeviceFileUID`, `GID` or `Mode` is not applied to them.
  A module built without `-DNV_RS_GPL_CLASS_DEVICE=1` (the default `make modules`) cannot make class devices, and its
  per-GPU nodes stay misc devices (`/sys/class/misc/nvidia-rs-rmapi-gpu<N>`).
- The number can change when the module is loaded again. Recreate containers that were started with
  `--device /dev/nvidia-uvm` before the update or the reload.

### Vulkan does not start, or `vulkaninfo` lists only `llvmpipe`

If `vkCreateInstance` returns `VK_ERROR_INCOMPATIBLE_DRIVER`, first check that `libEGL.so.1` is installed. NVIDIA's
Vulkan driver needs it and fails this way without it, with the stock kernel driver too
([test on an RTX 500 Ada Laptop](https://github.com/nvdriver/nvdriver/issues/1425#issuecomment-7729084159)):

```sh
ldconfig -p | grep 'libEGL\.so\.1'   # prints nothing when it is missing
```

The package is `libegl1` on Debian/Ubuntu and `libglvnd` on Arch.

`tools/rmapi_namespace_launcher.py` gives the program a private `/dev` without `/dev/dri`. `vulkaninfo --summary` and
creating a Vulkan device worked there on that card ([report](https://github.com/nvdriver/nvdriver/issues/1425#issuecomment-7839713907)), but
a program that opens a DRM render node, such as `tools/vm/vulkan_smoke.c`, finds none. Run it on the normal `/dev`
instead, with a DRM module loaded (see [Stage 1 and Stage 2](DESKTOP.md#stage-1-and-stage-2)).

One report is still unexplained: on an RTX 4060 with `580.178.04` userspace, `vulkaninfo` crashed in
`libnvidia-eglcore.so` under the launcher ([#1425](https://github.com/nvdriver/nvdriver/issues/1425)). If you see this, add a backtrace
(`coredumpctl gdb`), the `dmesg` output and your `master` commit to that issue.

### NVIDIA CDI refresh requires PyYAML

For NVIDIA Container Toolkit installations, nvdriver's CDI refresh hook adds a
read-only `/dev/char` mount so NVML can resolve nvdriver device nodes inside
containers. Install the PyYAML package for your system Python
(`python3-yaml` on Debian/Ubuntu, `python3-pyyaml` on Fedora/RHEL,
or `python-yaml` on Arch), then regenerate the spec:

```sh
sudo systemctl restart nvidia-cdi-refresh.service
```

### Bridge build fails with `modprobe: FATAL: could not get modversions ... No data available`

Some custom kernels (such as CachyOS or custom Gentoo kernels) disable `CONFIG_MODVERSIONS`. Update to the latest `master` (or pass `BUILD_BRIDGES=0 ./install.sh` to use `nvidia_rs.ko`'s built-in UVM).

### Firmware file not found (`gm20x.fw` / `gv100.fw` / `gp10x.fw` / `gsp_*.bin`)

On Maxwell 2 cards such as the GTX 980 (GM204), `Direct firmware load for
nvidia-rs/580.178.04/gm20x.fw failed with error -2` means the file was not found
when the driver requested it. Check `/lib/firmware/nvidia-rs/580.178.04/gm20x.fw`.
If the module loads from the initramfs, also check that the booted image contains
the pack (on Arch, use `lsinitcpio` on that image). A copy on the root filesystem
may not be available at that point. The log line alone does not explain a
later CUDA error or missing display output: in [#743](https://github.com/nvdriver/nvdriver/issues/743),
the DRM device registered after the failed firmware request.

- **Pre-GSP cards (Maxwell / Pascal / Volta):** Extract the signed firmware packs from your installed 580.178.04 driver package. With another version installed, or none, run `sh tools/fetch_580_kernel_object.sh` first and add `--rm-object target/stock-580.178.04/nv-kernel.o_binary` to the first command:
  ```sh
  sudo python3 tools/extract_gv100_firmware.py --family all
  sudo cp -r target/firmware/nvidia-rs /lib/firmware/
  ```
  Run both commands again after an update that adds records to a pack. `install.sh` extracts only the packs that are missing, so it keeps an older file. `gp100.fw` has 24 records; the older one had 10 and no graphics firmware.
  With `gp100_signed_gr=1` a Tesla P100 PCIe 16 GB also needs `nvidia/gp100/acr/bl.bin` and `nvidia/gp100/acr/ucode_unload.bin` of your distribution's `linux-firmware`. When one of the three files is missing or its structure is wrong, the GPU does not open and the kernel log names the file. Only the records of `gp100.fw` are compared with checksums: a changed byte in one of the two `linux-firmware` files is not noticed as long as the structure is intact. This version only checks the files; it does not put the protected region together from them, so a later version that does can still refuse a file.
- **GSP-RM cards (Turing / Ampere / Ada / Hopper / Blackwell):** Ensure `/lib/firmware/nvidia/<version>/gsp_tu10x.bin` or `gsp_ga10x.bin` is installed (provided by your distro's `linux-firmware` or NVIDIA driver package). Turing (TU10x/TU11x) release matching, module options and verification are covered in [TURING_GUIDE.md](TURING_GUIDE.md).
  Minimal cloud images (Debian/Fedora/Arch `cloud` images) ship none of it; on Ada the `nvidia/ad102/gsp/*-580.bin` boot files can be extracted from the NVIDIA `.run` with `tools/extract_gsp_boot_ucode.py` (see [the multi-distro field report](FIELD-REPORT-ad107-multi-distro.md)).

### BAR1 check fails while a firmware framebuffer holds the console

A firmware framebuffer can continue scanning the boot picture out of BAR1. One report on an RTX 3060 Ti ([#1838](https://github.com/nvdriver/nvdriver/issues/1838)) saw six BAR1-check failures with `efidrm` bound and passed the next open after unbinding it. Check `sudo cat /proc/iomem` for a framebuffer reservation; its presence alone does not establish the cause. Unbinding a framebuffer can blank the console, so have an independent means of access first. For the `efi-framebuffer.0` device in that report:

```sh
echo efi-framebuffer.0 | sudo tee /sys/bus/platform/drivers/efi-framebuffer/unbind
```

The device and driver names differ with `simpledrm` (see `/sys/bus/platform/drivers/`).

### GP104 recovery after a Devinit DMA timeout

If a GTX 1080 Ti, Tesla P40, Tesla P4, GTX 1070, Quadro P400, or a board admitted by `pascal_cold_post_unverified` logs `Devinit DMA retained`, close its clients and unbind its PCI function from `nvidia_rs`. The driver keeps the DMA buffers and pins the module, so an unload attempt reports that the module is in use. For a connected function, cleanup checks for disabled bus mastering and drained PCIe transactions while it is unbound; physical disconnect also allows the retained owner to be released.

Binding the connected function to `nvidia_rs` retries the drain during PCI probe. The probe returns `EAGAIN` while the old owner finishes cleanup. Once the kernel logs `Devinit DMA cleanup complete; BAR0 released`, bind again; this line can also follow physical disconnect, when there is no function to bind. If the device remains connected and the drain keeps failing, arrange a maintenance power cycle.

### Starting a Tesla P100 that no firmware initialized

A Tesla P100 stays uninitialized when no firmware runs its option ROM, for example in a VM without the ROM or on a host whose UEFI skips the slot. Its memory then has no size, and the kernel log says `GPU not started: its memory size cannot be measured`. Load the module with `gp100_cold_post=1`, and the first open starts the card from its own VBIOS, the way nouveau does. Only the Tesla P100 PCIe 16 GB (`10de:15f8`) is supported.

The kernel log has one `bringup note` per step. `4c47035d` is the result:

| `4c47035d` | Meaning |
| :--- | :--- |
| `00000000` | The card was cold and was started. All 16 memory partitions are there and add up to the size the card reports. |
| `00000001` | The card was already initialized. Nothing was written. |
| `800000xx` | Refused or failed; `4c470351` holds `xx` again in its top byte, then a detail. |

| `xx` | Reason |
| :--- | :--- |
| `01`, `02`, `07` | A register was unstable, read as a PRI error, or could not be read. `07` can also come after the start, when the result is checked. |
| `03` | Not a GP100 A1. |
| `04`, `05` | Neither initialized nor in the power-on state, for example because something else used the PMU since power-on, or not a `10de:15f8` (detail `088000`). |
| `06` | The card already had its attempt since the module was loaded. After a system sleep it gets one more, but only if the last one succeeded. |
| `10` to `15` | The VBIOS could not be read twice with the same content, has a layout this code does not know, or there was no memory to hold it. Nothing was written to the PMU. |
| `20` to `23` | The PMU upload, the VBIOS program or the start of the second VBIOS program failed. |
| `30` to `34` | The VBIOS program finished, but the memory is not complete. |

The power-on state was measured after the power had been cut. A card that was reset in another way, for example by VFIO between two guests, may not match it and is then refused with `05`.

When the kernel log says `Tesla P100 cold start failed after it began`, shut the machine down and cut its power before the next attempt. Go by this line, not by the number: it comes with every reason from `20` up, and with a late `07`. Later opens log another line, for example that the start is not repeated (`06`); the advice still holds. A reboot may leave the card as it is, and after a module reload a card whose start failed late can pass for an initialized one.

### `nvidia_rs` stays in use after `GSP-RM not confirmed stopped`

When a teardown cannot prove that GSP-RM stopped, the driver keeps the memory the firmware may still write, logs `quarantined DMA context retaining N allocations`, and refuses to use the GPU again. The kept memory pins the module, so `rmmod nvidia_rs` says it is in use although nothing is. The driver can reset the GPU with a function-level reset (FLR) and then free the memory. It never does that by itself. **Do not do this on a machine whose rules forbid GPU resets, such as geodd03 (AGENTS.md section 2).**

First unload the display modules and unbind the GPU and the other functions of the card (audio, and on some cards USB and USB-C: `0000:01:00.1` to `.3`). The reset is only for function 0, but nobody has tested it with their drivers active, and the driver does not check this. As root, with nothing using the GPU:

```sh
sudo rmmod nvidia_rs_drm nvidia_rs_modeset   # if loaded
for f in /sys/bus/pci/devices/0000:01:00.[0-7]; do [ -e "$f/driver" ] && basename "$f" | sudo tee "$f/driver/unbind"; done
ls -d /sys/bus/pci/devices/0000:01:00.*/driver   # must find nothing; otherwise stop here
```

Then reset the GPU, which frees the memory, and unload the module:

```sh
echo 0000:01:00.0 | sudo tee /sys/bus/pci/drivers/nvidia_rs/release_retained
sudo rmmod nvidia_rs
```

Afterwards, `echo 0000:01:00.1 | sudo tee /sys/bus/pci/drivers_probe` binds a function again.

Then load the module again; until it is reloaded it keeps refusing this GPU. When the write fails before the reset, nothing is freed. The kernel log has the error, and the GPU state before and after the reset if there was one:

| Error | Meaning |
|---|---|
| `EBUSY` | Before reset: the GPU still has a driver, virtual functions that are enabled or being removed, or another PCI operation is under way (try again; not reset). After reset: FLR completed and any matching retained sets were freed, but retained memory remained (for example a pinned PCI DMA claim whose original DMA configuration changed, or memory retained concurrently by a teardown worker; retry or restore the original IOMMU/DMA configuration / reboot). |
| `ENOENT` | Nothing that this switch can free is kept for this GPU. Something else holds the module, for example a buffer whose PCI lease could not be released (`PCIe DMA quiesce failed, keeping PCI lease` in the kernel log), which this switch neither resets nor frees. Not reset. |
| `EOPNOTSUPP` | No FLR, a GPU from before Turing or from Hopper on, or a GPU in D3hot that loses its config space on the way out. Not reset. |
| `ENODEV` | No PCI device with this address, or its registers read all ones (before or after the reset). |
| `EIO` | Config space does not answer (before or after the reset), or WPR2 or the GSP core say after the reset that the firmware may still run. |
| `ENOTTY` | The GPU did not come back from the FLR. |
| `ETIMEDOUT` | After the reset a PCIe transaction stayed pending, the GSP falcon did not halt, or the GPU's own boot did not finish. |
| `ENOSPC` | The GPU was reset, but the driver has no room to record that for the display buffers (more than 32 GPUs). |
| others, such as `ENOMEM` | The GPU could not be woken, enabled or mapped, or the IOMMU refused the reset. |

A second write tries again, with another reset if the first got that far. If it keeps failing, only a reboot helps. If a teardown worker gives up more memory later, the module is in use again: write once more, which resets the GPU once more. A clear WPR2 after the reset proves the reset only if WPR2 was set before it; otherwise it is a consistency check (`docs/STOCK_DIVERGENCES.md`, SD-49).

### Testing Safely Without Risking Your Host Desktop (VFIO VM)

If you have an iGPU or second GPU and IOMMU enabled, test `nvdriver` inside a disposable QEMU/KVM VFIO VM instead of bare metal:

```sh
sudo python3 tools/vm/run_vfio_guest.py --bdf 0000:01:00.0 --driver rust
```

---

## Upgrading nvdriver

You do **not** need to run `./uninstall.sh` or reboot just to upgrade to a newer commit or release tag. `./install.sh` compiles the new modules first (so a build failure leaves your running driver untouched), unloads the old `nvidia_rs*` modules, installs the new ones, and reloads them in place.

If `./install.sh` stops during the unload step with `Module nvidia_rs is in use` (or `ABORT: nvidia_rs is still loaded`), a running process still has a GPU device node open:

1. **Pull the new source:**
   ```sh
   # If HEAD is detached (for example after a release tag checkout), return to your branch first:
   # git checkout master
   git pull --ff-only
   # Or check out a specific release tag, e.g. git checkout v0.3.2
   ```
2. **Stop GPU users:**
   - Check which processes hold the GPU:
     ```sh
     sudo fuser -v /dev/nvidia* /dev/dri/card* /dev/dri/renderD* 2>/dev/null
     ```
   - Stop any CUDA/LLM workloads, Docker/Podman GPU containers, or `nvtop`/`nvidia-smi` monitors.
   - If `nvidia_rs_drm` is driving your active desktop session, switch to a virtual console (`Ctrl+Alt+F3`) and stop your display manager (for example `sudo systemctl stop gdm`, `sddm`, or `lightdm`).
3. **Rebuild and reload in place** using the same options you originally installed with (for example, keep `AUTOLOAD=1` and any custom `MODPROBE_ARGS` if you use boot-time autoloading):
   ```sh
   ./install.sh
   # Or, if you use boot-time autoloading:
   # AUTOLOAD=1 ./install.sh
   ```
   Then restart your display manager or GPU services (`sudo systemctl start gdm` / `sddm` / `lightdm`). If you use `AUTOLOAD=1` and your initramfs embeds GPU modules, rebuild the initramfs for the running kernel before you reboot (for example `sudo update-initramfs -u -k "$(uname -r)"` on Ubuntu/Debian, or the matching command in Step 5 above) so the next boot does not load the older module from the initramfs.
4. **If you upgraded the Linux kernel at the same time** (or cannot stop the active desktop session):
   - **Kernel upgrade:** boot into the target kernel first (since `./install.sh` requires `KREL` to match `uname -r`), or stage modules into a staging directory with `make modules_install KERNEL_UNAME=<target-krel> INSTALL_MOD_PATH=<staging-dir>`. When `AUTOLOAD=1` is enabled and your initramfs embeds GPU modules, rebuild the initramfs after installing (see Step 5 above).
   - **Desktop session cannot be stopped live:** boot into multi-user (non-graphical) target once (for example `sudo systemctl set-default multi-user.target` or add `systemd.unit=multi-user.target` on the kernel command line), run `./install.sh` from the console while no display manager holds `nvidia_rs_drm`, then restore `graphical.target` and reboot.

---

## Rolling Back / Uninstalling

To remove `nvdriver` and return to your distribution's stock `nvidia` or `nouveau` driver, first follow the [manual recovery steps](#trial-mode-autoload0-the-default), including removal of any manual Volta overrides. Remove any remaining `options nvidia_rs*` lines from customized files, preserving unrelated settings. Then remove the remaining installer files:

```sh
sudo systemctl disable --now nvdriver-devnodes.service 2>/dev/null || true
sudo rm -f \
  /etc/udev/rules.d/70-nvdriver.rules \
  /etc/systemd/system/nvdriver-devnodes.service \
  /etc/systemd/system/nvidia-cdi-refresh.service.d/10-nvdriver-dev-char.conf \
  /usr/local/sbin/nvdriver-bind-dev-nodes \
  /usr/local/sbin/nvdriver-cdi-patch
sudo rm -rf "/lib/modules/$(uname -r)/updates/nvdriver"
sudo depmod -a
sudo systemctl daemon-reload
```

Use the initramfs command for your distribution in Step 5, then reboot.

### NixOS Rollback

If you installed `nvdriver` via `configuration.nix`:
1. Remove `nvdriver` from `boot.extraModulePackages`, `"nvidia_rs"` from `boot.kernelModules`, and `nvdriverFirmware` from `hardware.firmware` (if added).
2. Remove `"nouveau"`, `"nvidia"`, `"nvidia_uvm"`, `"nvidia_modeset"`, and `"nvidia_drm"` from `boot.blacklistedKernelModules`.
3. Rebuild and reboot:
   ```sh
   sudo nixos-rebuild boot
   sudo reboot
   ```

The installer refuses existing administrator udev symlinks (including `/dev/null` masks). Publication validates the actual displaced entry against its snapshot and uses a no-clobber hard link; a concurrent mask or replacement is never silently overwritten. If an unexpected entry was displaced, it is restored without clobbering where possible, or retained in the reported private snapshot. Publication as well as rollback can briefly leave the live path absent. Cooperating invocations serialize on the existing policy-directory inode. Early permission-only adoption retains the prior file until old nvdriver removal is confirmed; ordinary failure or INT/TERM before that point restores it if the new policy is still the expected file. Rollback moves the displaced entry into a private snapshot before checking it, and restores with a no-clobber link. A replacement detected before or during rollback is preserved at the live path when possible, otherwise in the reported snapshot for explicit recovery. A non-cooperating administrator can still change the live path; the directory lock does not serialize arbitrary external writers, and rollback may briefly leave the path absent. SIGKILL/power loss is not a transactional rollback guarantee.
