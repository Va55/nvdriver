# Field report: GeForce RTX 4070 Ti SUPER (AD102, `10de:2689`, 16 GiB) on Fedora 43, kernel 7.2.11: host install with the NVIDIA Container Toolkit, and stock comparison in a VFIO guest

Status: **observed on physical silicon, 2026-12-28 and 2026-12-29**, GSP-RM `580.178.04`. The host install and the
container runs used bare `master` `c573fa66`; the VFIO guest runs used bare `master` `4436c1e8`. No PRs stacked.

`[O]` = observed on this hardware, `[A]` = derived from source or arithmetic, not measured.

Redacted: hostnames, user names, network addresses, local paths, GPU UUID and serial numbers. No firmware or VBIOS
contents are included.

### GPU, PCI ID & VRAM
- GeForce RTX 4070 Ti SUPER, `10de:2689`, the variant on AD102 silicon (`PMC_BOOT_0 192000a1`), VBIOS
  `95.02.6C.00.32`, 16376 MiB (`FB length 3ff800000`), PCIe Gen 4. [O]
- BAR1 is 16 GiB and maps all of VRAM 1:1 (`BAR1 window: VRAM 1:1 ... 400000000`). [O]
- The GPU and its HDMI audio function are alone in their IOMMU group. The boot display is the AMD iGPU; no monitor
  is attached to the NVIDIA card.

### Test environment
- **Host:** AMD Ryzen 5 8500G, 30 GiB RAM, Fedora 43, kernel `7.2.11-100.fc43.x86_64` (`CONFIG_MODVERSIONS=n`),
  Secure Boot off, no IOMMU options on the kernel command line. Headless, reached over SSH.
- **Stock driver:** RPM Fusion `akmod-nvidia` 580.178.04 (kernel modules in `extra/nvidia/*.ko.xz`, userspace in
  `/usr/lib64`).
- **Containers:** Docker 29.9.2, Podman 5.8.8, NVIDIA Container Toolkit 1.20.1, SELinux enforcing.
- **Guest:** `tools/vm/run_vfio_guest.py` and `tools/vm/vfio_parity_diff.py` with QEMU 10.1.5 (packages
  `qemu-system-x86-core` and `busybox`), `--rombar-off`. nvdriver reports
  `ga10x: sysinfo (hypervisor, passthru, ...) 3 1 ...` in the guest.

### Host install (trial mode)

```sh
LOAD_DESKTOP_KMS=0 BUILD_BRIDGES=0 ./install.sh
```

`make modules` takes about 1 min 30 s on this CPU. Two things were needed beyond `docs/INSTALL.md`, both specific to
this kind of host:

1. **Ada boot ucode.** The installer stopped with `Missing Ada firmware`: RPM Fusion keeps the 580.178.04 kernel
   source packed in `/usr/share/nvidia-kmod-580.178.04/nvidia-kmod-580.178.04-x86_64.tar.xz`, not under
   `/usr/src/nvidia-*`. Unpacking `kernel-open/nvidia/nv-kernel.o_binary` from it and passing its path as
   `GSP_RM_OBJECT=` let the installer stage the four `ad102/gsp/*-580.bin` files. [O] (#4106 teaches the staging
   script to read the archive.)
2. **The stock driver came back during the install.** The installer's `depmod` triggers the Container Toolkit's
   `nvidia-cdi-refresh.service`, which loads the stock modules a few seconds after the installer unloaded them. The
   installer then finished with `nvdriver installed and verified.` while stock `nvidia` owned the GPU. [O] (#4053.)
   Workaround used here, gone at the next boot:
   ```sh
   printf 'install %s /bin/false\n' nvidia nvidia_uvm nvidia_modeset nvidia_drm | sudo tee /run/modprobe.d/nvdriver-trial.conf
   sudo rmmod nvidia_uvm nvidia_modeset nvidia; sudo modprobe nvidia_rs
   sudo bash tools/bind_dev_nodes.sh --bind
   ```
   A display manager that holds `/dev/nvidia0` (SDDM's compositor did here) has to be stopped first.

After that: `nvidia_rs` bound to the GPU, `nvidia-smi` and a host CUDA program (context, 256 MiB allocation and
free) worked, and a llama.cpp server in a container loaded an 11.9 GiB model onto the GPU and generated at about
137 tokens/s (one prompt, 120 tokens; no stock number was taken for it). Kernel taint did not change. [O]

### NVIDIA Container Toolkit 1.20.1 on host `nvidia_rs`

All with the GPU bound to `nvidia_rs` on the host. "CUDA" means `llama-server --list-devices` in the container
listed `CUDA0: NVIDIA GeForce RTX 4070 Ti SUPER (15757 MiB, 15547 MiB free)`. [O]

| Way of passing the GPU | `nvidia-smi` | CUDA |
|---|---|---|
| `docker run --gpus all` | pass | pass, also as `--user 1000:1000` and with `--read-only` |
| `docker run --runtime=nvidia -e NVIDIA_VISIBLE_DEVICES=all` (and `=0`) | pass | pass (`all`) |
| `docker run --device nvidia.com/gpu=all` (and `=0`), CDI | pass | pass (`all`), also as `--user 1000:1000` |
| rootless `podman run --device nvidia.com/gpu=all --security-opt=label=disable` | pass | pass |
| rootless `podman run --device nvidia.com/gpu=all` (SELinux labels on) | `Failed to initialize NVML: Insufficient Permissions` | no device |

- `nvidia-container-cli info`, `nvidia-ctk cdi list` (three devices) and `nvidia-cdi-refresh.service` succeed. The
  generated spec carries the `/dev/char` mount that `nvdriver-cdi-patch` adds.
- Whether stock also needs `label=disable` for rootless Podman on this host was not tested.
- A container that was created before the module was (re)loaded has to be recreated, and the CDI spec refreshed
  (`sudo systemctl restart nvidia-cdi-refresh.service`): llama.cpp in such a container printed
  `ggml_cuda_init: failed to initialize CUDA: unknown error` and ran on the CPU without saying more. [O]
- While `nvidia_rs` is loaded, stock `nvidia.ko` cannot be loaded next to it. `nvidia-cdi-refresh.service` still runs
  `modprobe nvidia-modeset`; on the host that left one line, `nvidia_modeset: Unknown symbol nvidia_get_rm_ops`,
  the toolkit logged `failed to load NVIDIA kernel modules` and went on, and containers kept working. Forcing
  `insmod nvidia.ko` in a guest failed with `EEXIST` (`sysfs: cannot create duplicate filename '/module/nvidia'`,
  with a stack trace in the kernel log); `nvidia-smi` and the CUDA smoke suite passed afterwards. [O]
- [A] The service only runs when `modules.dep` lists a file named `nvidia.ko` (its `ExecCondition`); `nvidia_rs.ko`
  does not match. A host without the stock kernel module package would then get no CDI spec. Not tested.

### Stock vs nvdriver in a VFIO guest (`4436c1e8`)

```sh
sudo python3 tools/vm/vfio_parity_diff.py --bdf <bdf> --rombar-off \
    --stock-kmods-dir /lib/modules/$(uname -r)/extra/nvidia --out-dir <dir>
```

`target/stock-580.178.04/userspace` was filled with copies of the host's `/usr/lib64/libcuda.so*` and
`libnvidia-*.so*`. Until #4385 the run report records the host libraries as `absent` on a `/usr/lib64` host.

- Both arms pass the default CUDA smoke suite (8 of 8) and unload cleanly. GSP-RM is up 391 ms after booter-load. [O]
- The verdict is `failed` on three `nvidia-smi` fields: [O]

  | Field | Stock | nvdriver |
  |---|---|---|
  | Addressing mode | `HMM` | `None` |
  | BAR1 used / free | 1 MiB / 16383 MiB | 0 MiB / 16384 MiB |

- Reserved video memory is 433 MiB on stock and 619 MiB on nvdriver, so CUDA sees 15943 MiB and 15757 MiB. [O]
- `tools/vm/ga10x_core_parity.py`: `GA10X_CORE_PARITY_PASS` on both (nvdriver 19 pass, 1 skip; stock 18 pass,
  2 skips, the second being the `nvdriver` hwmon node). The only other difference in its output:
  `Runtime D3 status` is `Not supported` on nvdriver and `Disabled by default` on stock. [O]
- hwmon under nvdriver: `temp1..3_input`, `power1_average`, `power1_cap` (295 W), `in0_input`, clocks and
  utilisation, read after the first `nvidia-smi`. [O]

### Idle, load and fan (guest, `4436c1e8`)

`nvidia-smi --query-gpu` every 2 s. The load is `tools/vm/tensor_fp32_bench.py --iters 3000000 --repeats 3` in a
loop. [O]

| | nvdriver | stock |
|---|---|---|
| First 13 s after load | P0, 41 to 54 W | P0, 35 W |
| Idle after that | P8, 210 MHz, 8.4 to 9.4 W | stays P0, 35 to 37 W for the 3 minutes watched |
| Idle after a load | P8, 2.9 W | not measured |
| 150 s of load | P2, 2790 MHz, 99 to 106 W, 100 % | not measured |
| Fan | 30 % in the first sample after load, then 0 % below 49 °C, 30 % from 49 °C, 0 % again within 15 s of the load ending | 30 % throughout |
| Temperature | 36 °C idle, levels off at 51 °C under the load | 37 to 40 °C |

The stock numbers are not a fair idle comparison: without a client that keeps the device open, each `nvidia-smi`
call under stock took about 1.5 s, against about 0.1 s under nvdriver, which keeps GSP-RM up after load. No
persistence daemon was run.

### Not tested
Display output (nothing is connected), suspend and resume, `AUTOLOAD=1` and a reboot into nvdriver, the UVM and
modeset bridges, cuBLAS workloads (`cuda12_workload_matrix.py`, `vram_scatter_probe.py`: no CUDA toolkit on the
host), NVENC/NVDEC, Vulkan, and repeated reload cycles.
