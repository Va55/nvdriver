# RTX 4090 on Linux Mint 27, Cinnamon Wayland, 620.85.02

On 2027-01-01, Stage 1 drove DP-1 at **3840×2160, 160 Hz**. Stage 2 reached
`cinnamon-session.target` with a **black screen**. DisplayPort link training
failed even at the lower timing selected for the first modeset and every retry.
The next normal boot restored the stock desktop.

## Setup and reproduction

- Bare metal, one GeForce RTX 4090 (AD102, `10de:2684`, 24 GiB), one DP monitor.
- Linux Mint 27 x86-64, `7.0.0-56-generic`, LightDM `1.32.0+mint1+mint27`,
  Cinnamon `6.8.7+mint27`, Muffin `6.8.9+mint27`.
- NVIDIA open kernel modules for the stock reference, GSP-RM and userspace
  `620.85.02` (`620.85.02-0ubuntu0.26.04.1`). Both stages used unpatched
  [748c4defeab7b39bd85b7d5a2f04173bdf44afc3](https://github.com/nvdriver/nvdriver/commit/748c4defeab7b39bd85b7d5a2f04173bdf44afc3).

1. Save a stock CUDA reference with `tools/ada_single_gpu_trial.sh prepare`
   and `GSP_RM=620.85.02`. Build with `make modeset-bridge NV_RS_MODESET_RELEASE=620.85.02`.
2. Use a separate one-time boot to `multi-user.target` for each [stage](DESKTOP.md).
   A local loader used the installer's device rules, AD102 boot images and the
   matching `gsp_ga10x.bin` and `ucodes_ga10x.bin`. Start with the GPU unbound.
3. Load `nvidia_rs_dma_retention`, then `nvidia_rs` with the following parameters
   (substitute the GPU's PCI address for `<BDF>`).

   ```text
   compat_chardev_major=1 uvm_sysfs_compat=1 pci_target=<BDF>
   runtime_engines=1 enable_resizable_bar=0 gsp_abi=580
   ga10x_gsp_rm=620.85.02 driver_version=620.85.02
   ```

4. Load the display modules in order, then start LightDM with `cinnamon-wayland` autologin.

| Stage | Modules and parameters |
| --- | --- |
| 1 | `nvidia_rs_modeset_bridge`, stock `nvidia_modeset`, stock `nvidia_drm modeset=1` |
| 2 | `nvidia_rs_modeset virtual_display=0`, `nvidia_rs_drm modeset=1 compat_drm_name=1` |

## Stage 2 on the physical display

Display session initialization completed at 32.31 s (`core_class=0xc77d`,
`win_class=0xc67e`, `failed=none rc=0x0 err=0`). The first modeset began at
36.28 s. Cinnamon reached its session target at 37.85 s. Selected kernel lines follow.

```text
nvidia_rs_modeset: kms_validate_mode_locked: dpy 0x200: no SOR carries 3840x2160 pclk 1398400000 at 8 bpc (33562 Mbps, sink bw 0x1e lanes 4, state 1, manual 0)
nvidia_rs_modeset: head 0 modeset dpy 0x200 3840x2160 pclk 533250000 fb XR24 little-endian (0x34325258) -> 8 bpc (hw_active 0, hw_dpy 0x0)
nvidia_rs_modeset: DP ctrl 0x731343 dpy=0x200 st=0xffff connect_state st=0x0 mask=0x200 dpy_up=1 retry_ms=0
nvidia_rs_modeset: kms_dp_ctrl_train: dpy 0x200: DP_CTRL bw=0x14 lanes=4 refused st=0xffff err=0x80000000; retrying with fallback
nvidia_rs_modeset: kms_train_dp_link_locked: dpy 0x200: DP_CTRL train bw=0x14 lanes=4 st=0xffff err=0x80000000 flush=1
nvidia_rs_drm: head 0 flip commit failed (-5)
```

Validation rejected the 1398.4 MHz timing. All 49 modeset attempts used 533.25 MHz
(59.997 Hz from the 4000×2222 EDID totals). Both the initial and fallback requests
used HBR2 ×4. All 98 failed DP controls showed `dpy_up=1` on the connection query.
The journal records 48 final training errors and 48 failed flips, ending during
attempt 49. It contains no successful training, Xid, oops or panic.

## Stage 1 and verification

Native Wayland EGL/GLES swapped 96 frames and read back 8,192/8,192 pixels across
the first and last frames. Vulkan offscreen readback matched 4,096/4,096 pixels.
CUDA passed 37/37 checks and matched all 25 stock output digest groups [O].
`pageable_memory_access` was 0 on Stage 1 and 1 on stock.

The trial revision passed `tools/validate_all.sh --offline` and the bridge symbol
check. Module lists and error counts were checked against the boot journals.
The excerpts passed a scan for host and user names, paths, UUIDs, serials and
network addresses. Each stage ran once. Stage 2 rendering, suspend/resume and
clean module unload remain untested. Recovery used a reboot.
