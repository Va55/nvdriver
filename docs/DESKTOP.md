# Desktop setup and stock-module bridges

How to run the display stack on `nvidia_rs.ko`, and how to go back to the stock driver. Moved from the README.
Install the driver first: [INSTALL.md](INSTALL.md).

Seamless GPU reset and driver replacement while a desktop session keeps
running are tracked in [#2273](https://github.com/nvdriver/nvdriver/issues/2273).
The opt-in CUDA suspend and hibernation results in #2647 and #2663 do not
validate either operation.

## Stage 1 and Stage 2

- **Stage 1:** `nvidia_rs.ko` + modeset bridge + the stock `nvidia-modeset.ko`/`nvidia-drm.ko`.
- **Stage 2:** `nvidia_rs.ko` + `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko`, no stock module at all.

Stage 2 is for DRM/KMS clients, such as Wayland compositors and Xorg's `modesetting` driver. It does not run NVIDIA's
Xorg driver (`nvidia_drv.so`), which sets modes and flips through `/dev/nvidia-modeset`: `nvidia_rs_modeset.ko`
refuses those commits with `ENODEV`, and Xorg stops with `No valid modes`. Use Stage 1 for `nvidia_drv.so`.

Both stages can use the 580 driver or a [driver profile](DRIVER_PROFILES.md). With a profile, `nvidia_rs.ko`
boots that release's GSP-RM and presents its interfaces. One build of the Stage 2 modules covers all releases.
Stage 2 has only been checked offline on `615.71.09`, `620.73.04` and `621.73.03`.

On a [bare-metal RTX 4090 running Cinnamon Wayland](FIELD-REPORT-rtx-4090-ad102-620-mint-wayland.md)
with `620.85.02`, Stage 1 drove a 4K monitor at 160 Hz. Stage 2 failed DisplayPort link training at 4K 60 Hz.

`tools/install_desktop_boot.sh` adds GRUB entries for both stages. On Ubuntu and Debian it keeps the distribution's
entry with the stock driver as the default (`GRUB_DEFAULT=saved`, the nvidia_rs entries are one-shot through
`grub-reboot`), so a failed boot is one reboot away from a working desktop. Elsewhere it leaves `GRUB_DEFAULT` as it
is: check that the default is the stock entry, and pick it in the GRUB menu after a failed boot if it is not. Either
way the stock entry only helps while the stock modules may load: an earlier `./install.sh` with `AUTOLOAD=1` wrote
`/etc/modprobe.d/nvdriver.conf`, which blacklists them and turns `install nvidia` into `/bin/false`, and
`/etc/modules-load.d/nvdriver.conf`, which loads `nvidia_rs` at boot before the stock driver can claim the GPU.
Before relying on the stock entry, follow the
[trial-mode recovery steps](INSTALL.md#trial-mode-autoload0-the-default). They cover rerunning the installer with
your signing options, manual cleanup if it cannot run, Volta overrides and rebuilding the initramfs.
`tools/reload_stage1.sh` reloads Stage 1 on a running system from an SSH session.

## Bridges for the stock modules

`nvidia_rs.ko` has UVM built in and ships its own display modules. The bridges let NVIDIA's **stock** modules run on
top of it instead:

| Bridge | Build | Lets you load |
|---|---|---|
| `nvidia_rs_modeset_bridge.ko` | `make modeset-bridge` | stock `nvidia-modeset.ko` and `nvidia-drm.ko` (Stage 1 desktop, 580 driver) |
| the same, for a driver profile | `make modeset-bridge NV_RS_MODESET_RELEASE=615.71.09` | the stock modules of that release (with `ga10x_gsp_rm=615.71.09`; that release's `nvidia/615.71.09/gsp_ga10x.bin` and `ucodes_ga10x.bin` must be installed by its own driver, [docs/DRIVER_PROFILES.md](DRIVER_PROFILES.md)) |
| `nvidia_rs_uvm_bridge.ko` | `make uvm-bridge` | stock `nvidia-uvm.ko` |

Each build is checked against the stock symbol versions (`tools/check_modeset_symbol_conformance.py`,
`tools/check_uvm_symbol_conformance.py`). Without a target ABI the exact stock symbol/CRC check is skipped when the
installed `nvidia.ko` is not the reference release (`580.178.04`); set `TARGET_STOCK_ABI=580|620|<release>` to make
it mandatory ([docs/KERNEL_COMPAT.md](KERNEL_COMPAT.md)).

## Missing render node with `modeset=0`

Check PCI presence and driver binding separately from DRM registration. A
missing render node or an `ENODEV` error does not by itself establish that the
GPU disappeared. [#1744](https://github.com/nvdriver/nvdriver/issues/1744)
describes that ambiguity in an earlier revision of #1023, not a hardware
reproduction on `master`. The open PR records a fix for that case.

## SteamVR direct-mode troubleshooting

The [RTX 5090 field report (#3246)](https://github.com/nvdriver/nvdriver/issues/3246) tested a Valve Index
with Hyprland and Stage 1 on `620.85.02`. It records two distinct symptoms:

- **`VRInitError_Compositor_CannotDRMLeaseDisplay`:** on the reporter's dual-GPU setup, `DRI_PRIME=1`
  selected the iGPU after the DRM card order changed. Select the GPU connected to the headset by PCI
  address instead: `DRI_PRIME=pci-0000_01_00_0` worked for their `0000:01:00.0` GPU. Substitute your
  headset GPU's address.
- **Lease succeeds, but SteamVR runs at about 1 FPS:** the reporter saw 90 Hz vblank notifications
  while `GET_VBLANK_COUNTER` stayed fixed, with `Aborting WaitForPresent after 1 s` in SteamVR.
  The reporter recovered 90 Hz with the [vblank counter patch (#3245)](https://github.com/nvdriver/nvdriver/pull/3245)
  applied. Check whether your build includes that fix.
