# Field report: 2× GeForce RTX 5070 Ti (GB203, `10de:2c05`, 16 GiB) in VFIO on Linux `7.3.8`, GSP-RM `620.85.02` — Stage 2 graphics, cross-GPU DMA-BUF, dual-GPU CUDA P2P `llama.cpp`, and 10× companion endurance

Status: **observed on physical silicon, 2026-12-29**, bare `v0.5.0` (`be3dcf1c`), GSP-RM `620.85.02` (no PRs stacked).

`[O]` = observed on this hardware; `[A]` = derived from source or log comparison, not separately measured.

Redacted: hostnames, user names, local paths, GPU UUIDs, and serial numbers. No firmware or VBIOS contents are included.

## Hardware & Environment

| Item | Value |
|---|---|
| GPUs | 2× GeForce RTX 5070 Ti (`GB203`, `10de:2c05`, `PMC_BOOT_0 0x1b3000a1`, 16 GiB GDDR7, `FB length 0x3faf00000`) — Card 0 subsys `1043:89f6`, Card 1 subsys `1462:5310` `[O]` |
| BAR1 | Full 16 GiB ReBAR (`BAR1 window: VRAM 1:1 ... 0x3ffe00000`) on both cards `[O]` |
| Host | AMD X570 (`16` threads, `125 GiB` RAM), Arch/CachyOS Linux `7.3.8-1-cachyos` (`LLVM=1`, IBT enforced); separate display GPU on host; both `GB203` IOMMU groups (VGA + HDA) bound to `vfio-pci` at boot with `kvm`-group `/dev/vfio/{30,31}` permissions (QEMU invoked unprivileged via a local wrapper; upstream reproduction commands below use `sudo` as required by `tools/vm/run_vfio_guest.py`) `[O]` |
| Userspace & Firmware | Stock NVIDIA `620.85.02` userspace + `/lib/firmware/nvidia/620.85.02/gsp_{ga10x,tu10x}.bin` and `/lib/firmware/nvidia/gb202/gsp/{fmc,bootloader}-620.85.02.bin` `[O]` |
| Guest harness | Disposable QEMU/KVM Q35 (`tools/vm/run_vfio_guest.py --rombar-off`), dual-GPU runs behind QEMU `x3130` PCIe switch; guest RAM `4 GiB` (`4096 MiB`) for Stage 1/2 graphics & 10× endurance, `8 GiB` (`8192 MiB`) for Stock Dual A/B, and `16 GiB` (`16384 MiB`) for paired dual-GPU `llama.cpp` runs `[O]` |
| Build gate | `make LLVM=1 modules`, `tools/check_kernel_module.py` (`passed: true`, `largest_stack: 1024`, IBT enforced, `0` memcpy/memset), `tools/check_modeset_symbol_conformance.py` (`passed: true`) `[O]` |

## Reproduction

```sh
# 1. Build bare v0.5.0 (be3dcf1c) modules, modeset bridge, and repo test binaries
make LLVM=1 modules
python3 tools/check_kernel_module.py
make LLVM=1 NV_RS_MODESET_RELEASE=620.85.02 modeset-bridge
python3 tools/check_modeset_symbol_conformance.py
mkdir -p target/vk
cc -O2 tools/vm/vulkan_smoke.c -lvulkan -o target/vk/vulkan_smoke
cc -O2 tools/cuda_multigpu_parity.c -ldl -o target/cuda-multigpu-parity
cc -O2 tools/cuda_vmm_p2p_parity.c -ldl -o target/cuda-vmm-p2p-parity

# 2. Single-GPU Stage 2 VFIO run (4 GiB guest RAM; mount local GBM/EGL harness dir if running fbo_dmabuf_repro)
sudo env NV_RS_VM_RAM_MB=4096 python3 tools/vm/run_vfio_guest.py \
  --driver rust --bdf <gpu0_bdf> --rombar-off --home-mount <bin_dir> \
  --modparams 'ga10x_gsp_rm=620.85.02 compat_chardev_major=1' \
  --cmd 'sh -c "
    umount /dev/nvidiactl /dev/nvidia0 2>/dev/null || true
    rm -f /dev/nvidiactl /dev/nvidia0
    mknod -m 0666 /dev/nvidiactl c 195 255
    mknod -m 0666 /dev/nvidia0 c 195 0
    insmod /repo/kernel-open/nvidia_rs_modeset.ko
    insmod /repo/kernel-open/nvidia_rs_drm.ko modeset=1 fbdev=0 compat_drm_name=1
    ln -sf /dev/nvidia-rs-modeset /dev/nvidia-modeset
    rc=0
    run() { \"\$@\"; s=\$?; [ \"\$rc\" -ne 0 ] || rc=\$s; }
    run nvidia-smi -L
    run /repo/target/vk/vulkan_smoke /dev/dri/card0
    run <bin_dir>/fbo_dmabuf_repro /dev/dri/card0
    run python3 /repo/tools/vm/ga10x_cuda_smoke.py
    rmmod nvidia_rs_drm && rmmod nvidia_rs_modeset || { [ \"\$rc\" -ne 0 ] || rc=1; }
    exit \"\$rc\"
  "'

# 3. Dual-GPU Stage 2 + cross-GPU DMA-BUF + P2P VFIO run (4 GiB guest RAM)
sudo env NV_RS_VM_RAM_MB=4096 python3 tools/vm/run_vfio_guest.py \
  --driver rust --bdf <gpu0_bdf> --bdf <gpu1_bdf> --rombar-off --home-mount <bin_dir> \
  --modparams 'ga10x_gsp_rm=620.85.02 compat_chardev_major=1 force_p2p=0x11 dyn_bar1_p2p=1' \
  --cmd 'sh -c "
    umount /dev/nvidiactl /dev/nvidia0 /dev/nvidia1 2>/dev/null || true
    rm -f /dev/nvidiactl /dev/nvidia0 /dev/nvidia1
    mknod -m 0666 /dev/nvidiactl c 195 255
    mknod -m 0666 /dev/nvidia0 c 195 0
    mknod -m 0666 /dev/nvidia1 c 195 1
    insmod /repo/kernel-open/nvidia_rs_modeset.ko
    insmod /repo/kernel-open/nvidia_rs_drm.ko modeset=1 fbdev=0 compat_drm_name=1
    ln -sf /dev/nvidia-rs-modeset /dev/nvidia-modeset
    rc=0
    run() { \"\$@\"; s=\$?; [ \"\$rc\" -ne 0 ] || rc=\$s; }
    run /repo/target/vk/vulkan_smoke /dev/dri/card0
    run /repo/target/vk/vulkan_smoke /dev/dri/card1
    run <bin_dir>/fbo_dmabuf_repro /dev/dri/card0 /dev/dri/card1
    run <bin_dir>/fbo_dmabuf_repro /dev/dri/card1 /dev/dri/card0
    run /repo/target/cuda-multigpu-parity
    run /repo/target/cuda-vmm-p2p-parity
    rmmod nvidia_rs_drm && rmmod nvidia_rs_modeset || { [ \"\$rc\" -ne 0 ] || rc=1; }
    exit \"\$rc\"
  "'

# 4. Paired Stock 620.85.02 dual-GPU graphics control (8 GiB guest RAM)
sudo env NV_RS_VM_RAM_MB=8192 python3 tools/vm/run_vfio_guest.py \
  --driver stock --bdf <gpu0_bdf> --bdf <gpu1_bdf> --rombar-off --home-mount <bin_dir> \
  --modparams 'NVreg_RegistryDwords="RmOverrideInternalTimeoutsMs=30000;RmDefaultTimeout=30000"' \
  --cmd 'sh -c "
    # --driver stock loads nvidia.ko + nvidia-uvm.ko; load stock modeset/drm for /dev/dri/card*
    KDIR=\"/usr/lib/modules/\$(uname -r)/extramodules\"
    (insmod \"\$KDIR/nvidia-modeset.ko\" 2>/dev/null || (zstd -dc \"\$KDIR/nvidia-modeset.ko.zst\" > /tmp/nvidia-modeset.ko && insmod /tmp/nvidia-modeset.ko))
    (insmod \"\$KDIR/nvidia-drm.ko\" modeset=1 fbdev=0 2>/dev/null || (zstd -dc \"\$KDIR/nvidia-drm.ko.zst\" > /tmp/nvidia-drm.ko && insmod /tmp/nvidia-drm.ko modeset=1 fbdev=0))
    mknod -m 0666 /dev/nvidia-modeset c 195 254 2>/dev/null || true
    rc=0
    run() { \"\$@\"; s=\$?; [ \"\$rc\" -ne 0 ] || rc=\$s; }
    run /repo/target/vk/vulkan_smoke /dev/dri/card0
    run /repo/target/vk/vulkan_smoke /dev/dri/card1
    run <bin_dir>/fbo_dmabuf_repro /dev/dri/card0 /dev/dri/card1
    run <bin_dir>/fbo_dmabuf_repro /dev/dri/card1 /dev/dri/card0
    run /repo/target/cuda-multigpu-parity
    rmmod nvidia_drm && rmmod nvidia_modeset || { [ \"\$rc\" -ne 0 ] || rc=1; }
    exit \"\$rc\"
  "'

# 5. Paired dual-GPU llama.cpp runs (16 GiB guest RAM; identical --cmd on rust and stock)
# Stage llama.cpp CUDA binaries under <workdir>/bin and GGUF files under <workdir>/models,
# exposed at the same absolute path in the guest via --home-mount <workdir>.
sudo env NV_RS_VM_RAM_MB=16384 python3 tools/vm/run_vfio_guest.py \
  --driver rust --bdf <gpu0_bdf> --bdf <gpu1_bdf> --rombar-off \
  --home-mount <workdir> \
  --modparams 'ga10x_gsp_rm=620.85.02 compat_chardev_major=1 force_p2p=0x11 dyn_bar1_p2p=1' \
  --cmd 'sh -c "
    set -e
    <workdir>/bin/llama-completion -m <workdir>/models/smollm2-135m-instruct-q4_k_m.gguf \
      -p \"Explain in 3 concise bullets why GPUs accelerate matrix multiplication:\" \
      --temp 0 --seed 42 -ngl 99 -ts 1,1 -n 64 -no-cnv --no-display-prompt -lm none | sha256sum
    <workdir>/bin/llama-completion -m <workdir>/models/qwen2.5-7b-instruct-q4_k_m.gguf \
      -p \"Explain in 3 concise bullets why GPUs accelerate matrix multiplication:\" \
      --temp 0 --seed 42 -ngl 99 -ts 1,1 -n 48 -no-cnv --no-display-prompt -lm none | sha256sum
    <workdir>/bin/llama-bench -m <workdir>/models/qwen2.5-7b-instruct-q4_k_m.gguf -ngl 99 -ts 1/1 -sm layer -lm none -r 3 -p 512 -n 128
    /repo/target/cuda-multigpu-parity
  "'
```

(`vulkan_smoke`, `cuda-multigpu-parity`, and `cuda-vmm-p2p-parity` are built directly from this repository's `tools/vm/vulkan_smoke.c`, `tools/cuda_multigpu_parity.c`, and `tools/cuda_vmm_p2p_parity.c` under `/repo/target/`; `fbo_dmabuf_repro` is an external local GBM/EGL/GLES3 FBO + `dma-buf` import harness exposed via `--home-mount <bin_dir>`, and `llama-completion`/`llama-bench` are upstream `llama.cpp` CUDA binaries staged alongside the GGUF models under `--home-mount <workdir>`. Headless `Hyprland`, `ffmpeg` NVENC/NVDEC, `mpv` `--vo=gpu --gpu-context=waylandvk|wayland --hwdec=nvdec --frames=30`, and `Xwayland :99` + `glxinfo -B` ran inside the same Stage 2 guest sessions.)

### External binaries: build and placement

- **`llama-completion` and `llama-bench`:** upstream llama.cpp at the revision reported in section 2 (`218c576`), built with CUDA. The CUDA toolkit must be installed on the build host.

  ```sh
  git clone https://github.com/ggml-org/llama.cpp
  git -C llama.cpp checkout 218c576
  cmake -S llama.cpp -B llama.cpp/build -DGGML_CUDA=ON -DBUILD_SHARED_LIBS=OFF -DCMAKE_BUILD_TYPE=Release
  cmake --build llama.cpp/build --target llama-completion llama-bench -j
  mkdir -p <workdir>/bin
  cp llama.cpp/build/bin/llama-completion llama.cpp/build/bin/llama-bench <workdir>/bin/
  ```

- **GGUF models:** place `smollm2-135m-instruct-q4_k_m.gguf` and `qwen2.5-7b-instruct-q4_k_m.gguf` under `<workdir>/models/`, then check them against the SHA-256 values in section 2.
- **`fbo_dmabuf_repro`:** an external GBM/EGL/GLES3 FBO and `dma-buf` import harness. Its source is not in this repository and this report does not include it, so the cross-GPU DMA-BUF steps cannot be reproduced from this document alone. Place the built executable at `<bin_dir>/fbo_dmabuf_repro` with mode `0755`, so that the absolute path in the commands above resolves through `--home-mount <bin_dir>`.
- `llama-completion`, `llama-bench`, `fbo_dmabuf_repro`, and the `/repo/target/` test binaries are invoked by absolute guest path. The system commands in the reproduction (`nvidia-smi`, `python3`, `mknod`, `insmod`, `rmmod`, `sha256sum`) are resolved through the guest `PATH`.

## 1. Stage 2 (`nvidia_rs.ko` + `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko`, zero stock) vs Stage 1 vs Stock `620.85.02`

| Workload (`GB203`, `620.85.02` userspace) | Stage 2 Single (`4 GiB`, `0` stock) | Stage 2 Dual (`4 GiB`, `0` stock) | Stage 1 Dual (`4 GiB`, `modeset_bridge` + stock drm) | Stock `620.85.02` Dual (`8 GiB` control) |
|---|---|---|---|---|
| GSP-RM `620.85.02` boot (`GSP_INIT answered`) + `nvidia-smi -L` | **PASS** (`0x2d4b` = `11.6 s`) `[O]` | **PASS** (`0x2da5` = `11.7 s` / `0x2d6f` = `11.6 s`) `[O]` | **PASS** `[O]` | **PASS** (needs `RmDefaultTimeout=30000`) `[O]` |
| Display classes (`0xca7d`/`0xca7e` init & detach) | **PASS** (`rc=0`) `[O]` | **PASS** (`rc=0` × 2) `[O]` | stock modeset `[O]` | stock modeset `[O]` |
| Vulkan 1.4 (`1.4.357`): Transfer + Compute + 3D Depth Draw (`64×64`, `D24S8`) | **PASS** (`fnv1a=0x49850bc5`) `[O]` | **PASS** both cards (`0x49850bc5`) `[O]` | **PASS** both cards (`0x49850bc5`) `[O]` | **PASS** both cards (`0x49850bc5`) `[O]` |
| GLES 3.2 FBOs (`tex2d`, `rbo`) + `eglDupNativeFenceFDANDROID` | **PASS** (incl. same-GPU `dma-buf`, `0x8cd5` × 3, `fence_fd=27`) `[O]` | **PASS** (`tex2d` + `rbo` + `EGLSync`; same-GPU `dma-buf` not run in 2-arg dual script) `[O]` | **PASS** (`tex2d` + `rbo` + `EGLSync`) `[O]` | **PASS** (`tex2d` + `rbo` + `EGLSync`) `[O]` |
| Bidirectional cross-GPU `dma-buf` import (`card0 ↔ card1`) | n/a | **PASS** (`0x8cd5` both dirs, `fence_fd=36/37`) `[O]` | **FAIL** (`__nv_drm_gem_nvkms_prime_dup`, `0x3003`) `[O]` | **FAIL** (`__nv_drm_gem_nvkms_prime_dup`, `0x3003`) `[O]` |
| Headless `Hyprland` | **PASS** (`HEADLESS-1`) `[O]` | **PASS** (dual-GPU session, no `HEADLESS-1` output created) `[O]` | n/t (passed on Stage 1 Single) | n/t |
| `mpv` (`waylandvk` & `wayland` GL) + Xwayland GL 4.6 | **PASS** (`MPV_VK_RC=0`, `MPV_GL_RC=0` with `HEADLESS-1`; Xwayland GL 4.6 PASS) `[O]` | n/t (`mpv` returned `RC=2` without `HEADLESS-1`; Xwayland not run in dual script) | n/t (`mpv` returned `RC=2` on Stage 1 Single without `HEADLESS-1`) | n/t |
| NVENC + NVDEC (FFmpeg encode/decode) | **PASS** (`RC=0` / `RC=0`) `[O]` | **PASS** (`RC=0` / `RC=0`) `[O]` | n/t (passed on Stage 1 Single) | n/t |
| `fbdev=1` load / `vulkan_smoke` / clean unload | **PASS** (`clean_unload: true`) `[O]` | n/t | n/t | n/t |
| Concurrent dual-GPU CUDA P2P (`cuda-multigpu-parity` & `cuda-vmm-p2p-parity`) | `ga10x_cuda_smoke` `7/7` `[O]` | **PASS** (`0` mismatches, all 3 VMM/IPC/pool digests exact) `[O]` | **PASS** (`0` mismatches) `[O]` | `canAccessPeer=0` (direct P2P blocked) `[O]` |
| Clean `rmmod` & kernel VRAM teardown | **PASS** (`peak=0x46da000`, `teardown=0x24000`, `0` Xids) `[O]` | **PASS** (`teardown=0x24000` × 2, `0` Xids) `[O]` | **PASS** (`0` Xids) `[O]` | **PASS** (`0` Xids) `[O]` |

## 2. Paired `2× GB203` `llama.cpp` CUDA P2P Parity & Benchmark (`v0.5.0` vs Stock `620.85.02`)

- **Engine:** `llama.cpp` CUDA build `218c576 (1)` (`-ngl 99`, `-ts 1/1`, `-sm layer`, `-lm none`, default F16 KV cache).
  - `llama-completion`: greedy `--temp 0 --seed 42 -ngl 99 -ts 1,1 -no-cnv --no-display-prompt -lm none` with prompt `"Explain in 3 concise bullets why GPUs accelerate matrix multiplication:"` (`-n 64` for `smollm2-135m`, `-n 48` for `qwen2.5-7b`; cold run per model).
  - `llama-bench`: `-m qwen7b.gguf -ngl 99 -ts 1/1 -sm layer -lm none -r 3 -p 512 -n 128` (warm repeats). Note: `-sm row` failed identically on both `nvdriver` and stock `620.85.02` with `llama_model_load: error loading model: device CUDA0 does not support split buffers` `[O]`.
- **Models & exact SHA-256:**
  - `smollm2-135m-instruct-q4_k_m.gguf` (`98.87 MiB`): `2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d`
  - `qwen2.5-7b-instruct-q4_k_m.gguf` (`4.36 GiB`): `65b8fcd92af6b4fefa935c625d1ac27ea29dcb6ee14589c55a8f115ceaaa1423`
- Both drivers were tested in identical `16 GiB` (`16384 MiB`) QEMU/KVM VFIO guests over the same two `GB203` cards behind the `x3130` PCIe switch (`force_p2p=0x11 dyn_bar1_p2p=1` on `nvidia_rs`).

| Metric (`2× GB203`, `-ts 1/1 -sm layer`) | `nvdriver` `v0.5.0` (`be3dcf1c`) `[O]` | Stock `620.85.02` `[O]` | Delta / Parity |
|---|---|---|---|
| `smollm2-135m` greedy output SHA-256 (`64` tok) | `ccfd1607a898fd92e6ee604711e313c976f684613cf3e1bc046994a4596a18fe` | `ccfd1607a898fd92e6ee604711e313c976f684613cf3e1bc046994a4596a18fe` | **Bit-exact** |
| `smollm2-135m` `llama-completion` prompt (`12` tok) | `123.89 t/s` (`96.86 ms`) | `163.91 t/s` (`73.21 ms`) | cold single run |
| `smollm2-135m` `llama-completion` decode (`63` runs) | `975.82 t/s` (`64.56 ms`) | `958.98 t/s` (`65.70 ms`) | `+1.8%` |
| `qwen2.5-7b` greedy output SHA-256 (`48` tok) | `7ceb502e61c2e2bd256cfdd24b739fc32cc07f6d6c668400e4ab8d8480630eef` | `7ceb502e61c2e2bd256cfdd24b739fc32cc07f6d6c668400e4ab8d8480630eef` | **Bit-exact** |
| `qwen2.5-7b` `llama-completion` prompt (`13` tok) | `433.20 t/s` (`30.01 ms`) | `540.07 t/s` (`24.07 ms`) | cold single run |
| `qwen2.5-7b` `llama-completion` decode (`47` runs) | `158.27 t/s` (`296.96 ms`) | `160.81 t/s` (`292.28 ms`) | `-1.6%` |
| `qwen2.5-7b` `llama-bench` `pp512` (`-r 3`) | `8156.93 ± 325.73 t/s` | `8130.81 ± 353.26 t/s` | `+0.3%` (parity) |
| `qwen2.5-7b` `llama-bench` `tg128` (`-r 3`) | `164.56 ± 0.17 t/s` | `164.79 ± 0.20 t/s` | `-0.1%` (parity) |
| `cuda-multigpu-parity` `canAccessPeer` (`0↔1`) | **`1` (`all_peer_enabled: true`)** | `0` (`all_peer_enabled: false`) | **Direct PCIe P2P unlocked** |
| Direct P2P allreduce & store (`0xb5d717dc6f272486`) | **PASS (`0` mismatches)** | **FAIL (`rc=-1`, blocked by driver)** | **Unlocked on consumer GB203** |

## 3. Stage 2 `620.85.02` Endurance (`10×` Load / Render / Unload)

Ten consecutive cycles on a single `GB203` (`be3dcf1c`, `4 GiB` guest RAM) running `insmod nvidia_rs_modeset` + `insmod nvidia_rs_drm modeset=1 fbdev=0 compat_drm_name=1` → `vulkan_smoke` (`fnv1a=0x49850bc5`) + `fbo_dmabuf_repro` → `rmmod nvidia_rs_drm` + `rmmod nvidia_rs_modeset`:
- **Result:** `10/10 PASS` in `33.3 s`, `0` Xids, `0` kernel warnings, final kernel-side VRAM `peak=0x3ef9000`, `in use at teardown=0x24000` (zero leak across all 10 cycles), `clean_unload: true` `[O]`.

## 4. Log Excerpts (`[O]`, Stage 2 Dual `be3dcf1c`)

```text
nvidia_rs 0000:03:00.0: ga10x: gmc: GSP_INIT answered (ms after booter-load, NV_STATUS, static info bytes) 2da5 0 438 0
nvidia_rs 0000:03:00.0: ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 3ffe00000 3e9bfd000 3e9bdd000 3ecb64000
nvidia_rs_modeset: display session init: gpu_id=768 dev_inst=0 core_class=0xca7d win_class=0xca7e display_present=1 disp_bar0=1
nvidia_rs 0000:04:00.0: ga10x: gmc: GSP_INIT answered (ms after booter-load, NV_STATUS, static info bytes) 2d6f 0 400 0
nvidia_rs_modeset: display session init: gpu_id=1024 dev_inst=1 core_class=0xca7d win_class=0xca7e display_present=1 disp_bar0=1
VK_GRAPHICS_OK extent=64x64 depth_fmt=129 bg=2304 green=1024 red=768 fnv1a=0x49850bc5
[dmabuf_cross_gpu_fbo] fbo=3 status=0x8cd5 (COMPLETE) glErr=0x0000
eglCreateSyncKHR=... fence_fd=36 err=0x3000
nvidia_rs 0000:03:00.0: ga10x: kernel-side video memory: peak, in use at teardown, reserved 4358000 24000 13600000 0
nvidia_rs 0000:04:00.0: ga10x: kernel-side video memory: peak, in use at teardown, reserved 3b75000 24000 13600000 0
```

## 5. Rough Edges, Untested Paths & Hygiene

1. **Major-195 char nodes required for `620.85.02` GLES3/EGLSync `[O]`:** Without `compat_chardev_major=1` and real major-195 `/dev/nvidiactl` (`195:255`) and `/dev/nvidia{0,1}` (`195:{0,1}`) nodes (e.g., via `tools/bind_dev_nodes.sh`), `620.85.02` userspace fails GLES3 FBO completeness / EGLSync on both Stage 1 and Stage 2.
2. **Stage 1 / Stock `620.85.02` cross-GPU DMA-BUF (`0x3003`) `[O]`:** Stock `nvidia-drm` `620.85.02` rejects cross-GPU `dma-buf` import in `__nv_drm_gem_nvkms_prime_dup` (`EGL_BAD_ALLOC` `0x3003`) on both Stage 1 and stock `nvidia.ko`, whereas Stage 2 (`nvidia_rs_drm.ko` `#1210`) succeeds bidirectionally (`card0 ↔ card1`).
3. **Stock `620.85.02` VFIO GSP timeout `[O]`:** In QEMU VFIO, stock `620.85.02` hits its ~11 s default GSP timeout against `GB203`'s ~11.8 s guest `GSP_INIT` unless loaded with `NVreg_RegistryDwords="RmOverrideInternalTimeoutsMs=30000;RmDefaultTimeout=30000"`.
4. **`egl_fbo_repro` (`0x300c` / `XRGB2101010`) `[O]`:** Fails identically on both `nvidia_rs` Stage 2 and stock `620.85.02` (stock EGL/GBM behavior on `NATIVE_PIXMAP` / 10-bit surface, not an `nvdriver` divergence).
5. **Untested in this VFIO report:** `hwmon` registration and live sensor readings (not queried in these runs; note `ga10x: gmc: telemetry ... off` on 620.85.02), physical-monitor scanout, display hotplug, cursor plane, VRR, and suspend/resume.
6. **Verification & hygiene:** `tools/check_kernel_module.py` and `tools/check_modeset_symbol_conformance.py` passed on `be3dcf1c`; report and log excerpts scrubbed of hostnames, user names, local paths, GPU UUIDs, and serial numbers.
