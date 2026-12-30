# Field report: Quadro RTX 4000 Mobile (TU104GLM, 8 GiB) in a hybrid laptop, bare-metal NixOS 27.05 kernel 7.3.9-xanmod1: GSP-RM `580.196.07`, `nvidia-smi` and CUDA pass

Status: **observed on physical silicon, 2026-12-20.** Results are on bare `master` `f691271c28d2ce4ba5ca9512b78e0ce49f2ad196` with no PRs stacked. `origin/master` has since moved to `dc360358`; the new `ga10x` event callback change was not re-tested on this laptop.

`[O]` = observed on this hardware. `[A]` = derived from source/config or arithmetic, not measured here.

Redacted: hostnames, user names, LAN addresses, GPU UUID, local paths.

### GPU, PCI ID, VBIOS & VRAM

- NVIDIA Quadro RTX 4000 Mobile / Max-Q (TU104GLM, `10de:1eb6`, subsystem `17aa:2297`, rev a1), 8 GiB GDDR6.
- VBIOS `90.04.7D.00.15` reported by NVML; `dmesg` reports VBIOS image `0xe0`.
- PCI function `0000:01:00.0`; the NVIDIA HDA function is `0000:01:00.1` and is not used here.

### Test environment

- ThinkPad P53 laptop in **hybrid graphics** mode, bare metal (`Bare metal (single GPU / iGPU display)`). Intel UHD 630 (`00:02.0`, i915) drives the eDP-1 panel and the Hyprland/Wayland desktop; the NVIDIA GPU is used only through `nvidia_rs.ko`.
- No VFIO/QEMU, no IOMMU groups exposed to the GPU, Secure Boot off, no special GPU kernel cmdline parameters.

### Distro, kernel, rustc, stock userspace & nvdriver commit

- NixOS 27.05 (Axolotl), kernel `7.3.9-xanmod1` built with Clang/LLVM 23.1.6, `CONFIG_MODVERSIONS` not set, `CONFIG_DRM_TTM=m`, `CONFIG_X86_KERNEL_IBT=y`.
- Rust `1.100.0` with `x86_64-unknown-none`.
- Stock userspace `580.196.07` (`libcuda`, `libnvidia-ml`, `nvidia-smi`), GSP firmware `gsp_tu10x.bin` from the 580.196.07 package. CUDA toolkit `nvcc 13.5.79`.
- nvdriver: bare `master` **`f691271c28d2ce4ba5ca9512b78e0ce49f2ad196`** (2026-12-20), no PRs stacked.
  - `nvidia_rs.ko` sha256 `05bf14e1c7bb31de806ac1f03256de9b7486da301e66fae15bc745f7d6b84460`; vermagic `7.3.9-xanmod1 SMP preempt mod_unload`.
  - Only `nvidia_rs.ko` was built and loaded; `nvidia_rs_modeset.ko`, `nvidia_rs_drm.ko` and `nvidia_rs_peermem.ko` were not loaded.
- Module parameters: `pci_target=0000:01:00.0 runtime_engines=1 ga10x_gsp=1 driver_version=580.196.07 uvm_sysfs_compat=1`.
- NixOS integration:
  - kernel headers were prepared with `make olddefconfig prepare modules_prepare` from the matching kernel source/config, then `make modules` and `tools/check_kernel_module.py` passed;
  - udev rules create `/dev/char/195:255`, `/dev/char/195:0`, `/dev/char/504:0` links and set `0666` on the `nvidia-rs-*` nodes;
  - a oneshot systemd unit runs `tools/bind_dev_nodes.sh --bind` to expose `/dev/nvidiactl`, `/dev/nvidia0` and `/dev/nvidia-uvm` against the `nvidia_rs` nodes;
  - official `nvidia`, `nvidia_uvm`, `nvidia_modeset`, `nvidia_drm`, `nouveau` and `nvidiafb` modules are blacklisted for this trial generation.
  - This mirrors `install.sh`'s `nvdriver-devnodes.service` / udev behavior (the no-`/dev/nvidiactl` caveat seen on other NixOS reports was avoided).

### Milestones reached

- [ ] Offline gate passes (`cargo test --workspace`, `make modules`, `check_kernel_module.py`)
- [x] Module loads and binds GPU (`pci_target=0000:01:00.0`)
- [x] First-open bring-up completes (`bringup notes` logged, no oops/hang)
- [x] `nvidia-smi` reports GPU & live telemetry
- [x] `cuInit(0)` / CUDA smoke test passes
- [ ] Clean `rmmod nvidia_rs` (and stock recovery verified if tested)

The module build and `check_kernel_module.py` passed; full `tools/validate_all.sh --offline` was not run. Clean `rmmod`/reload was not tested in this session.

### Bring-up (cold boot, first open) `[O]`

```
nvidia_rs 0000:01:00.0: Rust PCI/DMA preparation complete; runtime engines armed for first open
nvidia_rs: /dev/nvidia-rsctl protocol 2 (runtime_engines=1)
nvidia_rs 0000:01:00.0: ga10x: GSP-RM 580 (gsp_abi is for gsp_bringup's path, not this one; driver_version picks 580.178.04 or 580.196.07) 0 0 0 0
nvidia_rs 0000:01:00.0: ga10x: GSP-RM release (580.196.07 = 1, else 580.178.04) 1 0 0 0
nvidia_rs 0000:01:00.0: ga10x: PMC_BOOT_0, GFW boot, WPR2 hi, GSP debug fuse 164000a1 3ff 0 1
nvidia_rs 0000:01:00.0: ga10x: VBIOS: image0, image 0xe0 at, FWSEC V2 desc, IMEM bytes f000 20000 3f124 9a00
nvidia_rs 0000:01:00.0: ga10x: fwsec-frts (halted, mbox0, mbox1, falcon) 1 0 0 110000
nvidia_rs 0000:01:00.0: ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 1ffe000 1ffee00
nvidia_rs 0000:01:00.0: ga10x: booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000
nvidia_rs 0000:01:00.0: ga10x: GSP-RM up: ms after booter-load, result 4ac 0 0 0
```

- No `#1252`-style `mbox0 = 0xb`; `booter-load` returned Falcon PC `0x840000` and GSP-RM came up in `0x4ac` ms.
- Kernel taint stayed at `12288` (out-of-tree + unsigned module); no Oops/BUG/panic and no `NVRM: Xid` lines. `nvdriver` hwmon reports `temp1_input=37812`, `power1_average=1771000`, `in0_input=606`.

### Non-zero RM/UVM controls observed `[O]`

```
rt RM_CONTROL cmd=0x2080012f status=0x56
rt RM_CONTROL cmd=0x20808546 status=0x56
rt RM_CONTROL cmd=0x2080014b status=0x57
rt RM_CONTROL cmd=0x20801357 status=0x56
rt RM_CONTROL cmd=0x2080852f status=0x56
rt RM_CONTROL cmd=0x208f1105 status=0x56
rt RM_CONTROL cmd=0x90e70113 status=0x55
nv_rs_rmapi_ioctl: callbacks suppressed
```

These did not block `nvidia-smi` or the CUDA tests below; listed for triage. No `RM_CONTROL` error caused a test failure in this session.

### `nvidia-smi` / NVML `[O]`

- `nvidia-smi`: Driver `580.196.07`, CUDA `13.0`, GSP Firmware `580.196.07`, Quadro RTX 4000, 8192 MiB total, 7786 MiB free idle, 40 °C, P8, 1.9–2.0 W, no processes.
- Clocks idle 300/405 MHz; max graphics 1560 MHz, max memory 6001 MHz.
- `/proc/driver/nvidia/gpus/0000:01:00.0/information`: Model Quadro RTX 4000, IRQ 186, DMA 47 bits, Device Minor 0, `Tensor FP32-Acc Rate: half`.
- hwmon: `temp1_input=37812`, `power1_average=1771000`, `in0_input=606`.

### CUDA tests `[O]`

Compiled with `nvcc 13.5.79 -arch=sm_75`:

- Device query: `Quadro RTX 4000`, cc `7.5`, 40 SMs, `totalGlobalMem=7785 MiB`, `managedMemory=1`, `concurrentKernels=1`, `unifiedAddressing=1`, `asyncEngineCount=3`, `maxThreadsPerBlock=1024`, `maxSharedMemoryPerBlockOptin=65536`, `maxRegistersPerBlock=65536`.
- Vector add (1,048,576 floats): mismatches `0`.
- `cudaMallocManaged` copy: mismatches `0`.
- Stream add: mismatches `0`.
- cuBLAS `512x512` SGEMM: beta=0 (expected 512) mismatches `0`; beta=1 (expected 1024) mismatches `0`.
- `cudaMalloc` + `cudaMemset`: 64, 256, 512, 1024, 2048, 4096 and 6144 MiB all succeeded (no >256 MiB failure observed on this TU104).
- Pinned host memory H2D → D2D → D2H: mismatches `0`.

### Vulkan on a later development build `[O]`

In a [follow-up to #2098](https://github.com/nvdriver/nvdriver/issues/2098#issuecomment-7895883484),
the same ThinkPad P53 ran `vkcube` with Wayland WSI on the Quadro RTX 4000 Mobile, and
`vulkaninfo --summary` passed with the NVIDIA ICD. The [test details](https://github.com/nvdriver/nvdriver/pull/1241#issuecomment-7895883043)
record `580.196.07` userspace and GSP firmware, with `nvidia_rs_modeset` and `nvidia_rs_drm` loaded.
The test stacked #1241, #1785 and #2097 on `6299a01b`; it was not a test of bare `master`.
Intel i915 still drove the internal panel. Physical NVIDIA DP/HDMI output and PRIME scanout were not tested.

### Not tested / limitations of the original run

- Native display/PRIME on the NVIDIA GPU: `nvidia_rs_drm`/`nvidia_rs_modeset` were not built or loaded; the desktop stays on Intel i915.
- NVENC/NVDEC, suspend/resume, and clean unbind/`rmmod`/reload were not tested.
- No full CUDA parity suite and no stock-driver head-to-head run on this host (compare #1152 for a VFIO TU104 parity report).
- Full `tools/validate_all.sh --offline` was not run; only the module build and kernel-module gate passed.

### Related

- #1152 TU104 (Quadro RTX 4000) VFIO head-to-head parity
- #1890 Turing installation and user guide
- #544 Quadro RTX 4000 level-9 bring-up
