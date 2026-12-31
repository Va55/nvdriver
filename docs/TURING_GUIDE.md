# Turing (TU10x / TU11x) installation and user guide

This guide covers NVIDIA Turing GPUs on `nvdriver` (`nvidia_rs.ko`) through the GSP-RM path: **TU102, TU104,
TU106** (`TU10x`) and **TU116, TU117** (`TU11x`), including GeForce RTX 20 / GTX 16 cards, Turing Quadro and
TITAN cards, and the Turing mining parts admitted by the driver. It covers firmware, installation, the module
options that matter on Turing, verification, power/thermal guidance, and current limitations.

Turing is a **GSP-RM-only** generation here (no pre-GSP path), uses MMU format V2, and loads the
`gsp_tu10x.bin` firmware family. Turing support is under active development: the [GPU support
matrix](GPU_SUPPORT_MATRIX.md) and [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md) track the
per-card status, and this guide is limited to behaviour verified on real hardware.

---

## 1. Verified status at a glance

| Die family | Representative cards | Verified status |
|---|---|---|
| **TU117** | GeForce GTX 1650, GTX 1630 (also MX450/MX550 laptops) | GTX 1650 (`10de:1f82`, 4 GiB, 256 MiB BAR1) in a VFIO guest on GSP-RM `580.178.04` and `580.196.07`: cold boot, `nvidia-smi`, `hwmon`, 10/10 warm reloads, hard-stop/FLR recovery, 25/25 CUDA parity digests equal to stock on the same VM, H.264/HEVC NVENC/NVDEC functional passes, and a 30-minute mixed soak. See [the TU117 field report](FIELD-REPORT-gtx1650-tu117-vfio.md). |
| **TU116** | GeForce GTX 1660 / 1660 SUPER / 1660 Ti, GTX 1650 SUPER, Turing mining parts | GTX 1660 SUPER (`10de:21c4`) reported GSP-RM boot, native CUDA kernel checks and clean unload in a VFIO guest in [#845](https://github.com/nvdriver/nvdriver/pull/845). |
| **TU106** | GeForce RTX 2060 / 2070, Quadro RTX 3000 | RTX 2060 reported GSP-RM boot and CUDA parity checks (25/25 equal digests) in [#436](https://github.com/nvdriver/nvdriver/issues/436). Separate RTX 2070 field reports cover compute, media and display on stacked integration branches, not bare `master`: [compute/display](FIELD-REPORT-rtx-2070-tu106-580-display-compute.md), [R13.2 follow-up](FIELD-REPORT-rtx-2070-tu106-580-r13-2.md). |
| **TU102** | Quadro RTX 6000 / 8000, TITAN RTX, RTX 2080 Ti | Quadro RTX 6000 (`10de:1e30`, 24 GiB, 256 MiB BAR1) in a VFIO guest on bare `master` with GSP-RM `580.178.04`: first open through the Turing FWSEC-FRTS / SEC2 booter / GSP-RM sequence, full 24 GiB and 256 MiB BAR1 visible, `nvidia-smi`/`-q` enumeration, CUDA context and kernel execution, read/copy bandwidth equal to stock `580.178.04` on the same guest, clean unload and stock restore without a reboot. In the matched `580.178.04` userspace arm, `nvidia-smi -q` reported no `Invalid Argument` fields (the earlier 620-userspace arm had 14, alongside rejected optional-query controls). Evidence is in the [TU102 field report](FIELD-REPORT-quadro-rtx6000-tu102-vfio.md). |
| **TU104** | GeForce RTX 2080, Tesla T4, Quadro RTX 4000 / 5000 | Quadro RTX 4000 (`10de:1eb1`) in a VFIO guest with GSP-RM `580.178.04`: `nvidia-smi`, 37/37 CUDA parity with digests equal to stock, and a two-GPU `llama.cpp` soak, on `28e7f956` plus the change merged as [#1135](https://github.com/nvdriver/nvdriver/pull/1135) ([#1133](https://github.com/nvdriver/nvdriver/issues/1133), [#1152](https://github.com/nvdriver/nvdriver/issues/1152)). The mobile card has a [field report](FIELD-REPORT-quadro-rtx4000-tu104glm-nixos.md). Tesla T4 is bring-up only (#3). Bare-metal `620.73.04` results come from a development tree; see the [GPU support matrix](GPU_SUPPORT_MATRIX.md#hardware-results-from-open-pull-requests). |
| **Turing mining** | CMP 50HX / 40HX / 30HX | Admitted in the unlocked product list with the Turing booters; the CMP 50HX has live runs, see its [field report](FIELD-REPORT-cmp-50hx-tu102.md); the others have offline coverage only. |

Notes:

- The **580.178.04** GSP-RM path is the primary, hardware-verified baseline. **580.196.07** is selected on the
  same R580 path with `driver_version=580.196.07`; it was compared against stock on the TU117 card above.
  On TU102 the field-report arm tested `580.178.04` only.
- Open issue [#1252](https://github.com/nvdriver/nvdriver/issues/1252) tracks `booter-load` halting
  with `mbox0 = 0xb` on TU117M and TU106M laptops and on a
  [desktop TU116 GTX 1650 (`10de:2188`)](https://github.com/nvdriver/nvdriver/issues/1252#issuecomment-7639335133).
  The separate desktop GTX 1650 in the TU117 report booted cold.
- **Quadro RTX 5000 Mobile** (TU104, `10de:1eb5`, 16 GiB), user report [#2142](https://github.com/nvdriver/nvdriver/issues/2142): on `master`
  `87e819b4` with `580.178.04` firmware and `620.85.02` userspace, on a bare-metal laptop whose Intel iGPU
  drives the display. First open, `nvidia-smi -L`, a 64-byte CUDA copy check and `qwen2.5:14b` inference
  with all 49 layers on the GPU worked. Pinned copy bandwidth was within about 1% of stock `620.85.02`, and
  cold-start inference was similar (22–24 tok/s). The CUDA parity suite was not run.
  - **Sustained load:** inference fell from about 22 to 16 tok/s over repeated runs while `SW Power Cap` stayed
    active. The cause is not established: one laptop fan was dead, and the
    [planned retest with controlled cooling](https://github.com/nvdriver/nvdriver/issues/2142#issuecomment-7903799187) has not been reported.
  - **Power controls:** `nvidia-smi` showed power as `ERR!`, `nvidia-smi -pl` was refused as unsupported, and
    `-lgc` was accepted but did not restore throughput. The report does not say whether stock accepts `-pl` on
    this laptop, and its userspace did not match the GSP-RM release (see
    [3.1](#31-match-the-nvidia-userspace-release-to-the-gsp-rm-release)).
- Display, graphics and full desktop use are **not** covered by this guide; see the [GPU support matrix](GPU_SUPPORT_MATRIX.md) for the
  verified graphics/display state of each Turing row.

---

## 2. How Turing boots on nvdriver

- **Firmware family:** Turing loads `gsp_tu10x.bin` from the selected GSP-RM release.
- **Default path:** `ga10x_gsp=1` is the default and is the path Turing uses. It boots GSP-RM
  `580.178.04`, or GSP-RM `580.196.07` when `driver_version=580.196.07` is set.
- **Booters are built in:** the module carries the Turing booter load/unload images for both R580 releases —
  TU102 for TU102/TU104/TU106 and TU116 for TU116/TU117. On the default `ga10x_gsp=1` path no external
  booter file is required. The `nvidia/tu102/gsp/booter_load-580.bin`-style paths belong to the non-default
  `gsp_bringup` path (`ga10x_gsp=0`).
- **R580 on the current tree:** `gsp_abi` selects the wire protocol for the `gsp_bringup` path and is not
  read by the default `ga10x_gsp=1` path; the GMCAPI `ga10x_gsp_rm` profiles (`615.71.09`, `620.x`) are
  AD10x-only on `master`. Turing `620` GSP-RM is not selectable on `master` — keep
  `ga10x_gsp=1 ga10x_gsp_rm=580` and use the R580 firmware. Trying `ga10x_gsp=0 gsp_abi=620` on a Turing card
  fails first open (for example `ETIMEDOUT` after stage 2 on TU102); see
  [docs/DRIVER_PROFILES.md](DRIVER_PROFILES.md).
- **Upstream #1818 GMCAPI stack (unmerged):** the upstream PR
  [#1818](https://github.com/nvdriver/nvdriver/pull/1818) stack adds Turing GMCAPI profiles. On that stack,
  `ga10x_gsp=1 ga10x_gsp_rm=620.73.04` with the 620.73.04 Turing firmware and its bundled 580.196.07 booters
  completed first open on a Quadro RTX 6000 (TU102) in a VFIO guest (GSP-RM 620.73.04 up, 24 GiB and
  256 MiB BAR1 visible, BAR1 identity check pass, clean unbind/rmmod). 620.73.04 userspace (`nvidia-smi -L`,
  CUDA, telemetry), unload/reload and soak were not yet tested, so treat Turing 620 as unvalidated until the
  stack lands and those runs are recorded.
- **Pass-through guests:** `gsp_passthru` / `gsp_primary` are auto-detected by default; VFIO guests need no
  special value.

---

## 3. Before installing

The general prerequisites — distro build packages, kernel headers matching `uname -r`, the pinned Rust
toolchain, and Secure Boot/MOK handling — are in [docs/INSTALL.md](INSTALL.md) Steps 1–2 and 3.

### 3.1 Match the NVIDIA userspace release to the GSP-RM release

Install the unmodified NVIDIA userspace (`libcuda.so`, `libnvidia-ml.so`, `nvidia-smi`, CUDA libraries) from
the **same release** that nvdriver boots:

| Kernel driver choice | Module parameter | NVIDIA userspace to install |
|---|---|---|
| Default | `driver_version=580.178.04` | NVIDIA `580.178.04` |
| Alternative R580 release | `driver_version=580.196.07` | NVIDIA `580.196.07` |
| Auto | `driver_version=auto` (default) | Matches negotiated clients; loads `580.178.04` firmware when that image is installed, so pin the release explicitly to match `580.196.07` userspace or on mixed hosts |

A release mismatch does not necessarily stop CUDA, but it can leave cross-version telemetry noise and
rejected optional-query controls. On a TU102 VFIO guest with **620.73.04 userspace against nvdriver's
580.178.04 GSP-RM**, `nvidia-smi -q` reported 14 `Invalid Argument` fields (including temperature, power and
requested power limit) and the kernel logged six rejected RM controls (a mix of `NOT_SUPPORTED` and
`OBJECT_NOT_FOUND`, not only size rejections); in the matched `580.178.04` userspace arm the `Invalid
Argument` count was 0 and persistence mode, the power limit and NVML fan control worked. Treat mismatched
userspace as a likely or contributing cause of such telemetry errors rather than the only possible one.
`./install.sh` warns when the installed userspace version differs from a configured `driver_version` (#1473).

Do not rely on `driver_version=auto` to fix a release mismatch. With both R580 firmware images installed,
`auto` selects `580.178.04` firmware even when the host's userspace is `580.196.07`, and client
negotiation does not change the booted release; pin `driver_version` to the installed userspace release
instead.

On hosts with mixed userspace versions, pin `driver_version` explicitly instead of relying on `auto`; a
620-series `nvidia-smi` opening the card can change the reported version for a later 580-series CUDA process
and make `cuInit` fail with error 803 ([#1581](https://github.com/nvdriver/nvdriver/issues/1581)).

### 3.2 Install the Turing firmware

Put the matching signed GSP-RM image where the kernel firmware loader finds it:

```text
/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin      # default release
/lib/firmware/nvidia/580.196.07/gsp_tu10x.bin      # only when driver_version=580.196.07
```

The image comes from your distribution's `linux-firmware`, the installed NVIDIA driver package, or an
extracted [nvdriver-firmware release](https://github.com/nvdriver/nvdriver-firmware/releases). The retained
`/usr/lib/firmware/nvdriver/<release>/gsp_tu10x.bin` store, its installer and lookup order are described in
[docs/GSP_FIRMWARE.md](GSP_FIRMWARE.md); stock firmware names keep precedence over the retained store.

- `./install.sh` copies any `gsp_*.bin` found under `/usr/src/nvidia*/firmware` into
  `/lib/firmware/nvidia/<release>/` when it runs. Verify that `gsp_tu10x.bin` is present for your chosen
  release after installation.
- **Never copy another release's GSP-RM image into a 580 directory** (for example a 620 or 595 blob into
  `580.178.04/`): the loader checks the image's release and per-chip signatures and will not accept it.
- No external booter file is needed for the default Turing path (see Section 2).

### 3.3 Pick a safe test target

Prefer a disposable VFIO QEMU/KVM guest (see [docs/GPU_BRINGUP_GUIDE.md](GPU_BRINGUP_GUIDE.md) Section 4
and `tools/vm/run_vfio_guest.py`). Find the GPU's PCI address and stop every process holding
`/dev/nvidia*` and `/dev/dri/renderD*` before unloading the stock modules:

```sh
lspci -nnD | grep -i nvidia
sudo fuser -v /dev/nvidia* /dev/dri/card* /dev/dri/renderD*
```

Without `sudo`, `fuser` misses the processes of other users. If it fails for any reason other than "no holders", do
not unload.

---

## 4. Installing and loading

### Option A — one-command install (recommended)

```sh
MODPROBE_ARGS="pci_target=0000:01:00.0 runtime_engines=1 ga10x_gsp=1 \
  driver_version=580.178.04 uvm_sysfs_compat=1" ./install.sh
```

Replace `0000:01:00.0` with the Turing GPU's address (use the full domain:bus:device.function form; a
comma-separated list or `*` is also accepted by `pci_target`). What `./install.sh` does, its Secure Boot
signing, firmware copy, `MODPROBE_ARGS` persistence and `AUTOLOAD` behaviour are described in
[docs/INSTALL.md](INSTALL.md) Step 4.

- By default `./install.sh` runs in **trial mode**: it loads `nvidia_rs` for the current boot and does not
  blacklist the stock driver, so a reboot returns to the stock `nvidia` driver. Use `AUTOLOAD=1`
  only on a dedicated machine whose bring-up you have verified, and repeat the same `MODPROBE_ARGS="..."` in that
  command: each run rewrites the saved options, and without them `pci_target` is `*` and `driver_version` is `auto`; then rebuild the initramfs per INSTALL.md
  Step 5.
- `uvm_sysfs_compat` (default `1`) exposes `/sys/module/nvidia_uvm` as a link to `/sys/module/nvidia_rs`
  when `nvidia_rs` owns the major-195 device nodes. CUDA userspace probes `/sys/module/nvidia_uvm/initstate`;
  without that link, `cuInit` can fail with error 999 (notably as root in a VFIO guest) even though
  `nvidia-smi` works. It also gives the UVM node the `nvidia-uvm` major in `/proc/devices`.
  Keep the default, or set `uvm_sysfs_compat=0` on a host where stock `nvidia_uvm` owns
  that name; where the link cannot be used, run CUDA workloads through `tools/rmapi_namespace_launcher.py`
  as shown in [docs/INSTALL.md](INSTALL.md) Troubleshooting.
- Add `disable_cuda_p2=1` only if you want the opt-in CUDA memory-clock behaviour described in Section 5.

### Option B — manual load for development or a single test

First build `kernel-open/nvidia_rs.ko` and `kernel-open/nvidia_rs_dma_retention.ko` with the build-only steps in
[docs/INSTALL.md](INSTALL.md#option-b-build-only--safe-offline-verification-does-not-touch-your-running-gpu)
(`cargo test --workspace --lib` and `make modules`); the manual load below needs both files. With Secure Boot
on, sign both modules with an enrolled key first:

```sh
sudo sh tools/sign_modules.sh kernel-open/nvidia_rs_dma_retention.ko kernel-open/nvidia_rs.ko
```

The script uses the default MOK paths; set `MOK_KEY` and `MOK_CERT` if your keys are elsewhere
([docs/INSTALL.md](INSTALL.md) Step 3). The build-only steps do not sign, and the kernel refuses an unsigned module.
On NixOS `/lib/modules/<kver>/build` is not populated, so the script cannot find `sign-file` and exits with an error.
Point it at the kernel development tree that contains `scripts/sign-file`, for example
`sudo KERNEL_OUTPUT=<path-to-kernel-dev> sh tools/sign_modules.sh ...`, or sign the modules by the signing steps in
[docs/INSTALL.md](INSTALL.md) Step 3 instead.
Then load the helper module. If this step prints an error, stop here: the stock driver is still in place.

```sh
# nvidia_rs.ko imports symbols from this helper module, and insmod resolves no dependencies.
# A helper from an earlier build stays loaded. srcversion can match after a rebuild with other flags, so compare the
# GNU build-id as well. If the two differ, or the build-id cannot be read, stop. `sudo rmmod nvidia_rs_dma_retention`
# is safe only while nvidia_rs is not loaded. If the helper is in use, do not force it: it still holds DMA memory of
# a GPU, until that GPU is unplugged or the host reboots.
(
  if [ -d /sys/module/nvidia_rs_dma_retention ]; then
    note_dir=$(mktemp -d) || exit 1
    note_ok=no
    objcopy -O binary --only-section=.note.gnu.build-id kernel-open/nvidia_rs_dma_retention.ko "$note_dir/dma_retention.note" &&
      sudo cmp -s "$note_dir/dma_retention.note" /sys/module/nvidia_rs_dma_retention/notes/.note.gnu.build-id && note_ok=yes
    rm -rf "$note_dir"
    [ "$note_ok" = yes ] ||
      { echo "nvidia_rs_dma_retention build-id differs from the new build or cannot be read: see the comment above" >&2; exit 1; }
  else
    sudo insmod kernel-open/nvidia_rs_dma_retention.ko
  fi
)
```

Now stop the GPU users, pause udev so that it does not load the stock
driver again, and swap the modules:

```sh
sudo udevadm settle --timeout=10 && sudo udevadm control --stop-exec-queue
sudo rmmod nvidia_uvm nvidia_drm nvidia_modeset nvidia
sudo insmod kernel-open/nvidia_rs.ko \
  pci_target=0000:01:00.0 runtime_engines=1 ga10x_gsp=1 \
  driver_version=580.178.04 uvm_sysfs_compat=1
sudo bash tools/bind_dev_nodes.sh --bind
sudo udevadm control --start-exec-queue
```

Run the last command after a failed step too: the queue is system-wide, and other devices wait for it.

The bind step exposes nvdriver's device nodes under the standard `/dev/nvidia*` names that unmodified
CUDA/NVML userspace opens, including `/dev/nvidia-uvm`; the `uvm_sysfs_compat` link alone only covers
`/sys/module/nvidia_uvm/initstate` and does not connect `/dev/nvidia-uvm`.

For repeated reloads while developing, use
`NV_RS_DEV_RELOAD_BDF=0000:01:00.0 sh tools/dev_reload.sh driver_version=580.178.04`; it unbinds only that
GPU and refuses other devices. The helper defaults only `pci_target` and `runtime_engines` (plus an enabled
`uvm_sysfs_compat` and loaded modeset/DRM options), does not read modprobe.d, and does not preserve
`driver_version`, so pass your pinned release and any other required load-time options as arguments (for
example `driver_version=580.196.07`). Note the
autoload race in the TU117 report: after `./install.sh`, opening any `/dev/nvidia*` node (even
`nvidia-smi --version`) can modprobe `nvidia_rs` with default options, after which a manual `insmod` fails
with `File exists` and the test silently runs with default parameters. Check
`/sys/module/nvidia_rs/parameters/` after loading, or temporarily add `install nvidia_rs /bin/false` to a
modprobe.d file while doing manual loads (direct `insmod` is unaffected).

### Clean unload and restoring stock

First stop every process using the GPU, including `nvidia-persistenced` and `nvdriver-tune.service` if they
are running. Then use one of the two paths below.

**Remove an `./install.sh` installation.** Run `sudo ./uninstall.sh`. It removes the `/dev/nvidia*` bind
mounts, unbinds the GPUs, unloads the companion modules and `nvidia_rs`, and removes the installed modules and
host configuration. Read its warnings: a module that is still in use stays loaded until the next boot.

**Unload only (for example after a manual load).** This is for a host where `nvidia_rs` drives one GPU. The
device aliases are shared, so with a second GPU bound these steps take `/dev/nvidia-uvm` away from it and
`rmmod` then fails. Run all three checks first:

```sh
ls -d /sys/bus/pci/drivers/nvidia_rs/*:*                # must list only the GPU you are unloading
sudo bash tools/bind_dev_nodes.sh --list-bound          # must succeed, with no "refusing unrelated mount"
find /dev -maxdepth 1 -type l \( -name nvidiactl -o -name nvidia-uvm -o -name nvidia-modeset \
    -o -name 'nvidia[0-9]*' -o -name nvidia-caps \)       # must print nothing
```

`--unbind` does not check what is mounted on the `/dev/nvidia*` paths, and it follows symlinks, while
`--list-bound` does not report them. Do not run it if the second command fails or the third prints a path.
The third check also covers `/dev/nvidia-caps`: `--unbind` removes the cap nodes inside it and then the
directory itself, and both follow a symlink.
Otherwise remove the device aliases, then the companion modules (`./install.sh` may have loaded DRM,
modeset, peermem or bridge modules), then unbind and unload `nvidia_rs`. Replace `0000:01:00.0` with the address the
first check printed, and stop if the unbind fails:

```sh
sudo bash tools/bind_dev_nodes.sh --unbind
for m in nvidia_rs_drm nvidia_rs_modeset nvidia_rs_peermem nvidia_rs_modeset_bridge nvidia_rs_uvm_bridge; do
  if [ -d "/sys/module/$m" ]; then sudo rmmod "$m"; fi
done
echo 0000:01:00.0 | sudo tee /sys/bus/pci/drivers/nvidia_rs/unbind >/dev/null
sudo rmmod nvidia_rs
```

A raw `rmmod` without the `--unbind` step leaves the bind mount on `/dev/nvidia-uvm`, so stock UVM cannot
use that path again. Unbind the GPU before `rmmod nvidia_rs`: the runtime worker keeps a module reference
while a GPU is bound.

Before loading the stock driver again, remove any boot policy that keeps it out. A trial install
(`AUTOLOAD=0`, the default) leaves the stock modules loadable. An `AUTOLOAD=1` install writes
`blacklist nvidia` and `install nvidia /bin/false` (and the same for `nvidia_drm`, `nvidia_modeset`
and `nvidia_uvm`) into `/etc/modprobe.d/nvdriver.conf`, and creates
`/etc/modules-load.d/nvdriver.conf` to autoload `nvidia_rs`. Run `sudo ./uninstall.sh` to remove the
installer-managed files (or remove those two files yourself), then load the stock modules:

```sh
sudo modprobe -a nvidia nvidia_uvm nvidia_modeset nvidia_drm
```

If an earlier install embedded a stock blacklist in the initramfs, rebuild the initramfs with your
distribution's command before rebooting so the stock driver can take the card back.

---

## 5. Module options that matter on Turing

These are the parameters used by the Turing field runs. Defaults are those of the current tree; all are
load-time options (set them at `insmod` or in `/etc/modprobe.d/nvdriver.conf`).

| Parameter | Default | Purpose and Turing notes |
|---|---|---|
| `pci_target` | `*` | PCI address(es) the driver may bind (`0000:bb:dd.f`). Set one address during bring-up. |
| `runtime_engines` | `1` | Runs the first-open bring-up and keeps the runtime engines live for `nvidia-smi`, CUDA and UVM. |
| `ga10x_gsp` | `1` | Turing's GSP-RM path. Keep `1`; `0` selects the diagnostic `gsp_bringup` path. |
| `ga10x_gsp_rm` | `580` | GMCAPI profiles are AD10x-only on `master`; keep `580` on Turing there. On the unmerged #1818 stack, `620.73.04` selects the Turing 620 profile (see Section 2). |
| `driver_version` | `auto` | On the default `ga10x_gsp=1` path this selects the GSP-RM release (`580.178.04` or `580.196.07`) and the reported NVIDIA version. Pin it to match your installed userspace. |
| `gsp_abi` | `620` | Wire-protocol selector for the `gsp_bringup` path only; the default Turing path does not read it. |
| `uvm_sysfs_compat` | `1` | Links `/sys/module/nvidia_uvm` to `/sys/module/nvidia_rs` when `nvidia_rs` owns major-195 nodes so CUDA's UVM presence probe succeeds, and registers the UVM node under the `nvidia-uvm` major; set `0` where stock `nvidia_uvm` owns that name (see Section 4). |
| `disable_cuda_p2` | `0` | **Opt-in.** Ignore the CUDA force-P2 memory-downclock control (`0x0080_1909`) and keep full P0 memory clocks during CUDA compute. On the TU102 Quadro RTX 6000 in a VFIO guest this held P0 / 7000 MHz and raised measured read bandwidth from 610.6 to 658.7 GB/s (+7.9%) and copy from 511.2 to 545.1 GB/s (+6.6%) at the 220 W cap. Stock `580.178.04` measured 610.5 / 511.5 GB/s. |
| `unlock_nvenc_sessions` | `1` | Removes the 8-session concurrent NVENC software cap; on the TU117 card, 12 staggered sessions succeeded (12/12) where stock stopped at 8. Simultaneous sessions can still hit the 256 MiB BAR1 map limit noted in Section 8. |
| `gpc_clk_offset_mhz`, `mem_clk_offset_mhz` | `0` | VBIOS-clamped GSP-RM GPU-core / memory VF offsets, applied at boot. On the TU102 Quadro RTX 6000 the GSP-RM domains were exposed but the VBIOS/GFW delta bounds read `[0, 0]` kHz, so nonzero requests clamped to a no-op; leave at `0` unless you are intentionally testing clock offsets. The VBIOS clamp is not a safety guarantee. |
| `gsp_route_trace` | `0` | Logs forwarded GSP-RM controls and mirrored allocations; diagnostic only. |

Turing-specific notes:

- The GV100 controls (`v100_hbm_ndiv`, `v100_p0_gpc_ndiv`, `v100_pmu_volt`, the PMU V/F and NAFLL code) are
  pre-GSP Volta machinery and do **not** apply to Turing. On Turing, clocks, V/F and power are owned by
  GSP-RM firmware; the host-side clock surface is the VBIOS-clamped offset pair above plus routed NVML
  controls.
- On `master` the GMCAPI driver profiles (`ga10x_gsp_rm=615...`/`620...`) apply to AD10x only and are
  refused on Turing (for example `gmc: a GMCAPI driver profile is for AD10x only`); keep the default 580
  release. The unmerged upstream #1818 stack adds a Turing `620.73.04` profile (Section 2).
- Other options listed in [docs/MODULE_PARAMETERS.md](MODULE_PARAMETERS.md) (`disable_ecc`, `force_p2p`, `unlock_tensor_fp32_acc`,
  `vram_limit_mb`, etc.) are documented there; this guide only lists the ones exercised on Turing.

---

## 6. Verify the load

### 6.1 Kernel log milestones

After load and the first open, confirm the Turing GSP-RM sequence in `dmesg`:

```sh
dmesg | grep -E 'nvidia_rs.*ga10x:|NVRM: Xid|BUG:|Oops' | tail -n 40
```

A healthy first open logs, in order:

- `ga10x: PMC_BOOT_0, GFW boot, WPR2 hi, GSP debug fuse ...`
- `ga10x: fwsec-frts ...` and `ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 ...`
- `ga10x: booter-load ...` and `ga10x: GSP-RM up: ms after booter-load, result ...` — the logged
  milliseconds value is hexadecimal: for example `0x502` is about 1282 ms, not 502 ms; the value varies by
  card
- `ga10x: static info: FB length, heap base, limit, BAR1 root ...` — `FB length` should show the card's full
  VRAM (for example `0x600000000` on a 24 GiB Quadro RTX 6000)
- `ga10x: heap split: user video memory from, to, kernel-side from, to ...`
- `ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0`
- `ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) ...` (for example `10000000`, 256 MiB, on a card with
  a 256 MiB BAR1 aperture)
- `ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 ...`
- `ga10x: CE scrubber active (engine, class, chid, token) ...` when the copy-engine VRAM scrubber is active
  (for example `b c5b5 8 80008` on the tested Turing cards)
- `ga10x: RUSD buffer linked ...`

If `GSP-RM up` appears but the `BAR1 check` words differ from `6a102b1a 51de0ba1`,
first open failed the BAR1 read/write check even though firmware started. The
first word is the read through BAR1 after a BAR0-window write; the second is
the read through the BAR0 window after a BAR1 write. In [#731](https://github.com/nvdriver/nvdriver/issues/731),
the words were `bad0acba 0` and setup stopped with `-5` (`EIO`). Those values do
not identify why the mapping failed. Include both words and the kernel log
from GSP startup through setup failure or teardown, along with the driver
commit, kernel version, and whether the card was the boot display.

A clean teardown logs `fwsec-sb: result, status 0 0 0 0` and `booter-unload: result, WPR2 lo, hi 0 ... 0 0`.
`ga10x: gsp_ga10x.bin` on Turing was a cosmetic label in older trees (fixed by the log-label change); the
loaded image is `gsp_tu10x.bin` for the selected release.

### 6.2 `nvidia-smi`, NVML and `hwmon`

```sh
timeout 15 nvidia-smi
timeout 15 nvidia-smi -q > /tmp/smi.txt
```

Expected with matched userspace: the card's name, the full memory size, VBIOS version, `GSP Firmware Version`
equal to the selected release (`580.178.04` or `580.196.07`), and populated temperature, power, fan and clock
fields with no `Invalid Argument` entries. With matched `580.178.04` userspace, `nvidia-smi -pm 1` and
`nvidia-smi -pl 220` (replace `220` with your card's safe limit) change the persistence mode and power limit
(verify with `nvidia-smi -q -d POWER`),
and NVML fan control (`nvmlDeviceSetFanSpeed_v2`) works.

Native `hwmon` telemetry works without NVML. The sensor directory also provides `temp1_input` in
millidegrees Celsius, `gpc_clock_mhz` and `mem_clock_mhz` in MHz, and `gpu_util_pct` and `mem_util_pct`
in percent. The board-power example handles both the newer and legacy filenames.
[Read board power through hwmon](MODULE_PARAMETERS.md#live-sysclasshwmon-telemetry--runtime-clock-tuning)

### 6.3 CUDA smoke checks

Start with the minimal driver-API round trip (no `nvcc` needed; needs the matching `libcuda.so.1`):

```sh
NV_CAPTURE_PCI_BUS_ID=0000:01:00.0 python3 tools/ioctl_capture/cuda_basic.py
```

`NV_CAPTURE_PCI_BUS_ID` selects and verifies that exact GPU, so on a multi-GPU host the run does not
silently test CUDA device 0; replace `0000:01:00.0` with your GPU PCI address. Without the variable the
script keeps its historical device-0 selection.

It performs `cuInit`, context creation, a host-to-device and device-to-host copy, and destroy. For a fuller
side-by-side comparison, from the repository root run `make native-hello`: it creates
`target/hardware-hello/` and builds the native test binary and `native_hello.sm70.cubin` with `nvcc`.
Then build the CUDA parity suite from `tools/cuda_parity_suite.c` and run it with that cubin and the
GPU's PCI address, as shown in the file header:

```sh
cc -O2 -Wall -Wextra tools/cuda_parity_suite.c -ldl -o target/hardware-hello/cuda-parity-suite
target/hardware-hello/cuda-parity-suite target/hardware-hello/native_hello.sm70.cubin 0000:01:00.0
```

Replace `0000:01:00.0` with your GPU PCI address (same domain:bus:device.function form as above).

`sm_70` is valid on Turing. Compare the suite's JSON output against the stock driver on the same guest.
The TU117 field report records 25/25 parity digests equal to stock on both R580 releases; the TU102 VFIO
runs matched stock read/copy bandwidth.

### 6.4 Clean unload check

Unload `nvidia_rs` as described in Section 4, then confirm `dmesg` has no `Xid`, `BUG:`, `Oops`, `WARNING:` or
hung-task lines from the run, and that the stock modules load and enumerate the card again without a reboot.

---

## 7. Power, cooling and clock guidance

- **Power limit:** read the card's own envelope from `nvidia-smi -q -d POWER`. On the Quadro RTX 6000
  (`10de:1e30`) stock `580.178.04` reports Min `100 W`, Default `260 W`, Max `260 W`; other Turing boards have
  different limits. Do not assume the 260 W figure applies to another SKU. For sustained loads use a
  conservative cap (for example `nvidia-smi -pl 220`) and make sure the cooling is adequate.
- **Fans:** with matched NVIDIA userspace, set a high fan speed before loading the GPU (NVML
  `nvmlDeviceSetFanSpeed_v2`) and confirm the reading. On cards with a weak cooler, shorten or skip sustained
  loads.
- **Stop conditions:** stop the load on any `Xid`, kernel `BUG`/`Oops`, unexpected hang, or a temperature
  approaching the card's slowdown threshold; capture `dmesg`, unload or reboot the guest, and record it.
- **CUDA memory clocks:** stock `libcuda` asks the driver to drop GDDR6 memory to P2 during CUDA compute;
  `disable_cuda_p2=1` is the opt-in to keep P0 during CUDA. It does not raise clocks above factory values and
  is measured at the same power cap (TU102 VFIO: +7.9% read / +6.6% copy at 220 W).
- **Clock/VF offsets:** Turing V/F is firmware-owned. The host parameters `gpc_clk_offset_mhz` and
  `mem_clk_offset_mhz` are clamped to VBIOS/GFW bounds; on the TU102 Quadro RTX 6000 those bounds were
  `[0, 0]`, making the parameters no-ops. Do not expect the GV100 HBM2 or NAFLL controls to work on Turing,
  and do not write raw clock, voltage or VBIOS registers. Voltage control is not exposed through nvdriver on
  Turing.

### 7.1 Who owns P-states on Turing

**The firmware side (GSP-RM) does. nvdriver runs no idle or power-cap governor on Turing and should not add
one.** The goal is stock's clocks and power at idle and under load. This answers
[#3180](https://github.com/nvdriver/nvdriver/issues/3180).

What supports this, by kind of evidence:

- **nvdriver source `[A]`:** `nv_rs_gpu_first_open` (`src/nvidia/kernel/adapter_start.rs`) sends every GSP-RM
  architecture to `boot_gsp_rm` and returns. `IdlePstateGovernor` and `PowerCapGovernor` are only
  instantiated in the pre-GSP runtime loop in `src/nvidia/kernel/pmu_bringup.rs`, which that path does not
  enter. The `idle_pstate*` module parameters therefore do nothing on Turing.
- **Stock host source `[A]`:** in NVIDIA's published `580.178.04` kernel RM, the files in
  [`src/nvidia/src/kernel/gpu/perf`](https://github.com/NVIDIA/open-gpu-kernel-modules/tree/580.178.04/src/nvidia/src/kernel/gpu/perf)
  contain no idle P-state policy. They pass requests such as boost, the CUDA clock limit and the AC/battery
  state to the physical RM, which is GSP-RM on these boards. nvdriver forwards the same kinds of request
  (`perf_boost` in `src/nvidia/kernel/gsp_route.rs`, for example).
- **Idle, stock `[T]` and nvdriver `[O]`:** on an RTX 2080 Ti (TU102, `580.196.07`) both settled at P8,
  300 MHz SM and 405 MHz memory in 8 of 8 samples
  ([report](FIELD-REPORT-rtx-2080ti-tu102-vfio-580-196.md#idle-power-and-clocks-o-t)).
- **CUDA load, stock `[T]` and nvdriver `[O]`:** on a Quadro RTX 6000 (TU102, `580.178.04`) both ran at P2 /
  6500 MHz with default options
  ([report](FIELD-REPORT-quadro-rtx6000-tu102-vfio-matched-580.md)).

Not established: how GSP-RM divides this work with the PMU inside the firmware, the idle voltage (the ~650 mV
figure is a GV100 value), and stock-matched idle on TU104, TU106, TU116, TU117 or the CMP 50HX.

**If a card seems stuck at P0,** rule these out before treating it as a driver bug:

1. Sampled too early. The 2080 Ti read P0 / 1965 MHz / 68 W seconds after load and P8 when sampled after
   12 to 15 minutes without clients. The time of the change was not recorded.
2. Different baselines. Compare with stock under `nvidia-smi -pm 1`. With persistence mode off and no other
   client holding the GPU open, stock can re-initialise it on each `nvidia-smi` call. The 2080 Ti report
   read P0 / 1350 MHz / about 28 W that way; other setups may differ.
3. A client is still open. CUDA and desktop programs can request a clock boost.
4. Mismatched userspace, which makes telemetry fields return `Invalid Argument` (Section 9). That alone says
   nothing about the P-state.

The CMP 50HX P0 / 1920 MHz readings ([#1958](https://github.com/nvdriver/nvdriver/issues/1958)) do not record
how long the card had been idle, so they do not show a fault yet. If P0 persists at steady idle where stock
reaches P8, look at the GSP-RM boot parameters and the forwarded perf/power controls, not at a host governor.

`nvdriver-tune` is not needed for stock P-state behaviour. TU102 calibration
([#1962](https://github.com/nvdriver/nvdriver/pull/1962), open) would be an opt-in offset on top of GSP-RM.

---

## 8. Known limitations on the current tree

- **Turing `620` GSP-RM is not selectable on current `master`.** Use the default R580 path (`580.178.04`, or
  `580.196.07` with `driver_version=580.196.07`). The old `ga10x_gsp=0 gsp_abi=620` arm fails first open
  with `ETIMEDOUT` on TU102, and `ga10x_gsp_rm` profiles are AD10x-only on `master`. The unmerged upstream
  #1818 GMCAPI stack boots GSP-RM 620.73.04 on TU102 through `ga10x_gsp=1 ga10x_gsp_rm=620.73.04` with
  580.196.07 booters (Section 2); full 620.73.04 userspace, CUDA, telemetry, reload and soak validation is
  still pending, so do not treat 620 on Turing as supported.
- **Managed allocations above 256 MiB:** on the tree used for the CUDA matrix run, a single
  `cuMemAllocManaged` request of 256 MiB + 4 KiB, 512 MiB, 1 GiB or 4 GiB returned CUDA error 999 with
  `rt UVM mmap ... rc=-12`, while 64/256 MiB succeeded. Current `master` removes that per-request cap and
  allows managed mmaps larger than 256 MiB within the host-RAM budget
  ([#1886](https://github.com/nvdriver/nvdriver/pull/1886), which reports the 4 GiB managed case on TU102 in
  a VFIO guest passing). Re-run the managed case on your tree; a request above the host-RAM budget is still
  rejected. The 24 GiB TU102 card drove a 20 GiB device allocation and a 31 s kernel in the CUDA matrix.
- **Multi-context and large video mappings on 256 MiB BAR1 cards:** on the earlier trees used for the field
  reports, Turing CPU mappings of VRAM went through the static 1:1 BAR1 window. On a 256 MiB BAR1 card, a
  second `cuCtxCreate` in one process failed with CUDA status 1 and `rt RM_MAP_MEMORY ... status=0x1f` on the
  24 GiB Quadro RTX 6000 in the field arm, and the 3rd/4th context in one process failed the same way on the
  4 GiB GTX 1650 at the time of the TU117 report; separate processes (one context each) and two contexts on
  the GTX 1650 worked. Current `master` enables hybrid static-low + dynamic-high BAR1 on non-ReBAR MMU v2
  GSP-RM GPUs ([#1913](https://github.com/nvdriver/nvdriver/pull/1913)): a small static prefix stays 1:1
  mapped and the rest of the BAR1 aperture maps allocations above it dynamically, with a fail-closed fallback
  to static 1:1 on error. Re-test multi-context, large video mappings and concurrent-encoder workloads on
  your tree; the 0x1f failures above predate #1913.
- **`cuDeviceTotalMem` / reserved-memory accounting:** on the earlier trees used for the field reports,
  stock's reserved-heap carve (GR-context reserve, PMA, access map, CPU-RM reserved memory) was larger than
  nvdriver's on some Turing boards (TU117 report: 3,895,132,160 B stock vs 4,024,893,440 B nvdriver; NVML FB
  Reserved 382 vs 258 MiB). Current `master` models the stock CPU-RM total on the 580 Turing path
  ([#1887](https://github.com/nvdriver/nvdriver/pull/1887), matching stock on TU102 and TU117); re-check on
  your tree. This affects how much VRAM CUDA reports, not the card's physical capacity.
- **Fresh multi-GiB `cuMemAlloc` latency:** older trees took 44.2 s for a fresh 3 GiB allocation on GTX 1650
  against 52.9 ms on stock ([#839](https://github.com/nvdriver/nvdriver/issues/839)); the CE scrubber on
  current `master` targets that zeroing cost, and the TU117 field report records a fresh 3 GiB allocation in
  26 ms (stock 26–28 ms). Measure on your tree/card before relying on allocation latency.
- **Simultaneous NVENC sessions and the BAR1 map limit.** On the 4 GiB GTX 1650, 12 staggered sessions
  succeeded, but 12 started at once or a single encoder alongside a 100 MiB CUDA filler could fail with
  `RM_MAP_MEMORY` 0x1f at the time of the report; that was the static BAR1 window above, not an NVENC
  session-count cap (`unlock_nvenc_sessions=1`). The hybrid dynamic BAR1 work (#1913) targets this; re-test
  on your tree.
- **Xid reporting and recovery:** stock-format `NVRM: Xid` printing for GSP-RM Xids and MMU-fault recovery are
  on the current tree (for example `Xid 31` on a deliberate bad-address kernel). See the field reports for
  the per-tree evidence; an Xid is always a stop signal for the load.
- **Display / graphics:** see the [GPU support matrix](GPU_SUPPORT_MATRIX.md). Turing display and Vulkan/OpenGL work is reported on
  stacked integration branches (RTX 2070 TU106 field reports), not on bare `master`; this guide does not claim
  desktop/display support for Turing.
- **Laptop/MX parts:** see the open #1252 caveat above.

---

## 9. Troubleshooting

| Symptom | Likely cause and fix |
|---|---|
| `nvidia-smi`: `No devices found`, or first open fails with `-ENOENT` for `gsp_tu10x.bin` | The chosen release's `gsp_tu10x.bin` is missing or in the wrong version directory. Install `/lib/firmware/nvidia/<release>/gsp_tu10x.bin` (or the retained `nvdriver/<release>/` store) for the release selected by `driver_version`. Do not rename a different release's file into the directory. |
| `nvidia-smi -q` shows `Invalid Argument` for temperature/power/fan/clocks, summary shows `ERR!` for power, and `dmesg` has lines like `rt RM_CONTROL cmd=0x2080014b status=0x57` | **Likely/contributing cause: userspace/GSP-RM release mismatch** (cross-version replies also include `NOT_SUPPORTED`/`OBJECT_NOT_FOUND`). Install NVIDIA userspace for the same release as the booted GSP-RM (`580.178.04` or `580.196.07`) and pin `driver_version` to that release. Do not rely on `driver_version=auto` for this fix: with both R580 firmware images installed it selects `580.178.04`, and client negotiation does not change the booted release. |
| `cuInit` returns 999 while `nvidia-smi` works, especially as root in a VFIO guest | CUDA's UVM sysfs probe could not find `/sys/module/nvidia_uvm/initstate`. The link is on by default (`uvm_sysfs_compat=1`) when `nvidia_rs` owns major 195; if it was turned off with `uvm_sysfs_compat=0`, load `nvidia_rs` with `uvm_sysfs_compat=1`, or run the workload through `tools/rmapi_namespace_launcher.py` per [docs/INSTALL.md](INSTALL.md) Troubleshooting. |
| `Failed to initialize NVML: GPU access blocked by the operating system` | The NVIDIA userspace library did not see `/sys/module/nvidia/initstate == "live"`, usually because `nvidia_rs` does not own `/dev/nvidia*` or stock `nvidia` reloaded. Follow the namespace-launcher / modprobe steps in [docs/INSTALL.md](INSTALL.md) Troubleshooting. |
| Manual `insmod nvidia_rs.ko` fails with `File exists`, or your parameters were ignored | A `/dev/nvidia*` open auto-modprobed `nvidia_rs` with default options (after `install.sh` wrote the char-major alias). Stop holders, use `tools/dev_reload.sh` with `NV_RS_DEV_RELOAD_BDF`, check `/sys/module/nvidia_rs/parameters/`, or temporarily add `install nvidia_rs /bin/false` to modprobe.d for manual loads. |
| `rmmod nvidia_rs` reports the module is in use | A process still holds `/dev/nvidia*` (CUDA, `nvidia-smi`, containers, or a session node). A loaded companion module (`nvidia_rs_drm`, `nvidia_rs_modeset`, a bridge) also holds it. Stop the processes, then follow the unload order in Section 4: device aliases, companion modules, GPU unbind, `rmmod nvidia_rs`. |
| First open with `ga10x_gsp=0 gsp_abi=620` stops after stage 2 with `ETIMEDOUT`; or `ga10x_gsp_rm=615` is refused | The `gsp_bringup` 620 arm is not wired and GMCAPI profiles are AD10x-only on `master`. Use the default `ga10x_gsp=1 ga10x_gsp_rm=580` with a 580 GSP-RM image; the unmerged #1818 stack uses `ga10x_gsp=1 ga10x_gsp_rm=620.73.04` instead (Section 2). |
| `RM_MAP_MEMORY ... status=0x1f` during a second context or concurrent encoder | On earlier trees a video object was placed above the 256 MiB static BAR1 window. Current `master` enables hybrid dynamic BAR1 on non-ReBAR MMU v2 GSP-RM GPUs ([#1913](https://github.com/nvdriver/nvdriver/pull/1913)); check dmesg for a BAR1 fallback, and note that one context per process works. See Section 8. |
| Turing boot halts with `booter-load ... mbox0 = 0xb` | See [#1252](https://github.com/nvdriver/nvdriver/issues/1252) for reports on TU117M and TU106M laptops and a desktop TU116 GTX 1650 (`10de:2188`). |
| Any `Xid`, `Oops`, `BUG:` or hang | Stop the load, save `dmesg`, unload or reboot the guest, and report with the details from [docs/GPU_BRINGUP_GUIDE.md](GPU_BRINGUP_GUIDE.md) Section 6 (GPU PCI ID, kernel, userspace version, driver commit, logs). |

---

## 10. Related documentation

- [docs/INSTALL.md](INSTALL.md) — distro prerequisites, Secure Boot, installer options, upgrading, rollback.
- [docs/GPU_BRINGUP_GUIDE.md](GPU_BRINGUP_GUIDE.md) — safe VFIO and bare-metal bring-up, filing reports.
- [docs/GSP_FIRMWARE.md](GSP_FIRMWARE.md) — GSP image layout, retained firmware store, integrity rules.
- [docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md) — architecture support matrix and verified parity tables.
- [docs/GPU_SUPPORT_MATRIX.md](GPU_SUPPORT_MATRIX.md) — support per GPU and feature.
- [docs/MODULE_PARAMETERS.md](MODULE_PARAMETERS.md) — module parameter list.
- [docs/FIELD-REPORT-gtx1650-tu117-vfio.md](FIELD-REPORT-gtx1650-tu117-vfio.md) — Turing TU117 live results.
- [docs/FIELD-REPORT-rtx-2070-tu106-580-display-compute.md](FIELD-REPORT-rtx-2070-tu106-580-display-compute.md) and [the R13.2 follow-up](FIELD-REPORT-rtx-2070-tu106-580-r13-2.md) — TU106 compute/media/display reports (stacked branches).
