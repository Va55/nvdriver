# Features

Goals and the full list of what `nvdriver` does today, including every unlocked restriction. Moved from the README.

## Highlights on Tesla V100

On Tesla V100 (`GV100`), `nvdriver` ships default-on VBIOS-driven PMU VOLT dynamic V/F scaling, a 5 Hz live power-cap governor (`nvidia-smi -pl`), automatic P8 `300 MHz / 650 mV` idle (`25.83 W`, `-38.5%` vs. stock), and opt-in HBM2 clock scaling up to `1107 MHz` (V100S factory spec, +26.2% memory bandwidth, `1,040.75 GB/s` per card / `8.33 TB/s` across 8× V100 via `v100_hbm_ndiv=82` or per-card auto-calibration with [`nvdriver-tune`](AUTO_TUNE.md)), alongside live `nvidia-smi` / `hwmon` telemetry. The V100 HBM2 clock unlock builds on the hardware work of [arikamidotnet](https://github.com/arikamidotnet) and [FBR-ROM/FBR-RAM-Downloader](https://github.com/FBR-ROM/FBR-RAM-Downloader). Higher HBM2 clocks are not stable on every card: see the warning at `v100_hbm_ndiv` in [MODULE_PARAMETERS.md](MODULE_PARAMETERS.md#install--module-options).

## Goals

- **Core Linux driver:** Native `#![no_std]` Rust bring-up for Maxwell through Blackwell and Rubin. Handles PCI/MMU/Pre-GSP and GSP-RM boot, `nvidia-smi`/NVML, `/sys/class/hwmon` sensors, clocks/power/thermals, NVENC/NVDEC, multi-GPU P2P/NVLink/RDMA, S3/RTD3 suspend, and both `x86_64` and `arm64`.
- **CUDA and compute:** Drop-in support for unmodified `libcuda.so`, UVM, PyTorch, cuDNN, NCCL, and `llama.cpp`, matching or beating the proprietary driver where hardware locks can be removed.
- **3D graphics (Vulkan and OpenGL):** Full hardware-accelerated rendering and compute with unmodified Vulkan and OpenGL stacks, including headless and PRIME render offload on datacenter and mining cards.
  Rendering support does not establish Vulkan direct-display support. On
  `8a1d6efc`, [#2492](https://github.com/nvdriver/nvdriver/issues/2492)
  documents that committed NVKMS `SET_MODE` and `FLIP` requests through
  `/dev/nvidia-modeset` returned `ENODEV`; the DRM atomic path is separate.
  The later [NVKMS client layout update (#3536)](https://github.com/nvdriver/nvdriver/pull/3536)
  kept commit requests refused. [#3263](https://github.com/nvdriver/nvdriver/pull/3263)
  tightened R580 `FLIP` dry-run checks without changing the commit result.
- **Linux desktop (video output):** Native display output for Wayland and X11 through `nvidia_rs_modeset.ko` and `nvidia_rs_drm.ko`: VBIOS DCB connector enumeration, KMS CRTC/plane/encoder pipelines, DP/HDMI/eDP link training, EDID, hotplug, and VRR/G-Sync on display-capable cards.

## What it does today

- **Unmodified userspace compatibility:** Runs stock `libcuda.so`, `libnvidia-ml.so`, `nvidia-smi`, `libnvidia-encode.so`, `libnvcuvid.so`, Vulkan/OpenGL userspace, PyTorch, cuDNN, NCCL, and `llama.cpp`, plus stock `nvidia-uvm.ko` and `nvidia-modeset.ko`/`nvidia-drm.ko` via version-aware bridges.
- **No artificial software locks:** Enables PCIe and Dynamic BAR1 P2P (`RMDynBar1P2PEnable=1` + `RMDisableFeatureDisablement=1`, plus optional PCIe P2P Atomics), Resizable BAR1 by default, native Linux `dma-buf` + `P2PDMA` (including opt-in dynamic `move_notify` importers via `dmabuf_p2p_dynamic=1`) / GPUDirect RDMA (the Linux `dma-buf` backend is a GPL-symbol opt-in, built with `NV_RS_GPL_DMABUF`; the default non-GPL build returns `-EOPNOTSUPP` for dma-buf exports, while the GPUDirect RDMA P2P page-table helpers stay active), opt-in PCIe Relaxed Ordering (`NVreg_EnablePCIERelaxedOrderingMode=1|2`, alias `enable_pcie_relaxed_ordering`, #1974), GSP-RM `NVreg_RegistryDwords` and `NVreg_RegistryDwordsPerDevice` forwarding (#1973), unrestricted NVENC sessions (`unlock_nvenc_sessions=1` default, verified 12/12 concurrent streams vs. 8/12 stock) and telemetry, opt-in GSP-RM CUDA Force-P2 removal (`disable_cuda_p2=1`), live runtime-writable (`0644`) VBIOS-clamped clock offsets, VF curve pass-through (`0x2080_9032`–`d035`), and undervolt clock ceilings (`gpc_clk_offset_mhz`, `mem_clk_offset_mhz`, `gpc_clk_max_mhz`, and per-BDF `gpc_clk_offset_map`/`mem_clk_offset_map`/`gpc_clk_max_map`, #1982), laptop Dynamic Boost ACPI `NVPCF` (`0x0000_013b`) bridging and opt-in AC-only VBIOS-clamped TGP overrides (`allow_laptop_tgp_override=1` + live `laptop_tgp_target_mw` with automatic DC unplug/teardown rollback, #1990), full compute on mining cards (`CMP 100-210`, `170HX`, `90HX`, `70HX`, `P102-100`; Turing `CMP 50HX`/`40HX`/`30HX` are offline only in the [support matrix](GPU_SUPPORT_MATRIX.md)), opt-in SM Speed-Select FP32-accumulate Tensor unlock (`unlock_tensor_fp32_acc=1`), unprivileged hardware profiling (`unpriv_profiling=1` by default for non-root `ncu`/`nsys`/CUPTI), zero-reboot ECC toggle (`disable_ecc=1`), and vGPU/SR-IOV without CPUID or GRID licensing timers.
- **Opt-in HBM2/HBM2e, GDDR5X, and automatic per-GPU tuning (`nvdriver-tune`):** Supports live runtime-writable HBM2 clock scaling on V100 (`v100_hbm_ndiv=82` for `1107 MHz` / +26.2% bandwidth; by default the card's own memory clock, for example `877.5 MHz` on a Tesla V100-SXM2, for safety across all cards), multi-gen HBM2/HBM2e profiles for P100 and A100 (`p100_hbm_ndiv`, `ga100_hbm_ndiv`, verified with `tools/hbm_gate.py`), Pascal GP102/GP104 GDDR5X timing profiles (`gddr5x_timing_profile`), and [`nvdriver-tune`](AUTO_TUNE.md) — a pure-Rust, zero-dependency companion tool installed by `./install.sh` that performs idle-only per-silicon calibration, stores hardware-ID-bound profiles, and runs a live `/dev/kmsg` fault ratchet. Higher HBM2 clocks are not stable on every card: see the warning at `v100_hbm_ndiv` in [MODULE_PARAMETERS.md](MODULE_PARAMETERS.md#install--module-options).
- **Native telemetry (`nvidia-smi` + `/sys/class/hwmon`)**
  - Per-GPU `hwmon` sensors serve `lm-sensors`, `btop`, `nvtop` and Prometheus `node_exporter`.
    Depending on the GPU, they report edge temperature (`temp1_input`), GPU hotspot (`temp2_input`)
    and VRAM junction (`temp3_input`) via `0x2080_853a`/`853b` [#1977], `power1_average` on legacy
    providers, `power1_cap`, `in0_input`, `gpc_clock_mhz`, `mem_clock_mhz`, `gpu_util_pct`,
    `mem_util_pct` and `pstate`. Fan-equipped GV100s expose read-only `fan1_input` and `pwm1`.
    Opt in with `hwmon_12vhpwr_pins=1|2` for `curr1..6`/`in1..6` per-pin 12V-2x6 guard and
    PMGR multi-rail telemetry [#1986].
  - NVML/RMAPI telemetry includes the PROM BIT VBIOS version, GPU and memory utilization from
    `NV_PPWR_PMU_IDLE_COUNT` and PMGR I2C INA3221 power readings.
    `/proc/driver/nvidia/gpus/<bdf>/power` reports Dynamic Boost status.
  - [PCI sysfs](DRIVER_PROFILES.md#pci-binding-status-in-sysfs) reports saved binding status for
    all bound GPUs. On GV100, `nvdriver/bar1_static_bytes` reports the verified static BAR1 mapping size.
  - Only Quadro GV100 (`10de:1dba`) and Tesla V100 PCIe 16 GiB (`10de:1db4`) expose
    [client VRAM](DRIVER_PROFILES.md#client-vram-in-sysfs) in `nvdriver/vram_*`. On these two verified
    PCIe boards, the worker caches board power (`power1_input`), `power2_input` (`pcie_slot_12v`),
    `power3_input` (`external_12v`), thermal limits (`temp1_max`, `temp1_crit`), the slowdown alarm
    (`temp1_max_alarm`), hotspot (`temp2_input`) and HBM2 junction (`temp3_input`).
    `power1_average` returns `ENODATA` on both.
  - [`tools/nvdriver_status.py`](MODULE_PARAMETERS.md#read-only-telemetry-cli-toolsnvdriver_statuspy)
    provides read-only JSON. Use `python3 tools/collect_field_report.py --telemetry <BDF>` to include telemetry in field reports.
- **x86_64 and ARM64 PCIe (`ARCH=arm64`):** Builds for `x86_64-unknown-none` and `aarch64-unknown-none` (`-C target-feature=-neon,-fp-armv8`) with explicit non-coherent DMA cache sync (`dma_sync_single_for_cpu`/`device`) for ARM64 PCIe boards (RK3588, Ampere Altra, Apple Silicon Linux).
- **Pre-GSP and GSP-RM in one driver:** Drives Maxwell, Pascal, and Volta natively in Rust alongside Turing, Ampere, Hopper, Ada Lovelace, Blackwell (`620.70.06` GSP-RM default, `580` compat), and Rubin (`GR100`). Hopper, Blackwell 1 and Rubin are verified offline only so far; support per GPU is in [GPU_SUPPORT_MATRIX.md](GPU_SUPPORT_MATRIX.md).
- **Kernel ABI hygiene:** `#![no_std]` Rust core linked into a thin Linux C shim, audited on every build for zero GOT relocations, zero SIMD/x87, zero `memcpy`/`memset`/`memmove`/`strlen` leaks, zero unwind sections, stack frames `<= 1,024` bytes, and `CONFIG_MITIGATION_RETHUNK`, `CONFIG_MITIGATION_SLS`, `CONFIG_X86_KERNEL_IBT`, and `CONFIG_CALL_PADDING` compatibility across Linux 5.15–7.3+.
- **Live Linux desktop video output, 3D graphics & HDMI audio (GA102 & AD107):** Verified Dual-4K@60Hz GNOME Wayland desktop (`DP-2` + `HDMI-1`), smooth OpenGL (`Xonotic` at 250 fps), and Vulkan + sparse resources (`Counter-Strike 2`) on physical RTX 3080 Ti via `nvidia_rs.ko` + `nvidia_rs_modeset_bridge.ko`, plus **standalone Stage 2** (`nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko`) on physical RTX 4060 (`AD107`): `3440×1440@50Hz` KMS/Wayland with `0x00da` SemSurf RM waiters (`glmark2-wayland` `6,182`, `vkmark` `11,392`, `kmscube` `49.98 fps`), `CursorImm` PIO fastpath (`5.6 µs/move`), async tearing flips (`102.1 fps`), 4K60 NVDEC/VA-API playback, and HDMI audio ELD + 48 kHz ALSA PCM ([field report](FIELD-REPORT-rtx-4060-ad107-desktop-video.md)).
- **Tested on 8× & 4× physical V100s:** Verified side-by-side against stock NVIDIA `580.178.04` on 8× physical Tesla V100-SXM2-32GB (256 GiB VRAM) and 4× V100-SXM2-16GB: 77/77 CUDA Parity Suite checks, 8-GPU PyTorch/NCCL `AllReduce` (`59.71 GB/s` BusBW, `max_err = 0.0`), `8.33 TB/s` aggregate HBM2 STREAM Triad (at `1107 MHz`), multi-GPU FP16/FP32 GEMM and `llama.cpp`, 25.781 Gbps NVLink 2.0 (`48.22 GB/s` unidir / `96.43 GB/s` bidir across 24/24 links), 5 Hz live power-cap governor + P8 `300 MHz / 650 mV` idle (`25.83 W`), H.264/HEVC NVENC & NVDEC, S3/S4 suspend/resume, and automatic Xid 13/31/32/48 RC fault recovery with clean module unload.
