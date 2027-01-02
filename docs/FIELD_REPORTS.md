# Field reports

Summaries of independent installs on real hardware. Each heading links the full report. Moved from the README.

## Contributing a report

Add your report as `docs/FIELD-REPORT-<gpu>-<environment>.md`.
Under [Reports](#reports), add a heading, a short summary and a link to the report.
Use the [RTX 500 Ada Laptop VFIO report](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md)
as an example of how to record an installation and its observed results.

- Record the date, GPU model, PCI vendor/device ID, VRAM, bare-metal or VFIO
  setup, distro, kernel, driver and userspace versions, and nvdriver commit.
- Describe the steps needed to reproduce the setup and what works. Include
  workload results and relevant log excerpts.
- Document rough edges and untested paths. Identify which results were
  observed on physical hardware and which came from source analysis.
- For hwmon, report registration and sensor readings separately. The `nvdriver`
  hwmon node can exist before live samples are available, and reads can return
  `No data available`. In the [RTX A2000 report (#1344)](https://github.com/nvdriver/nvdriver/issues/1344),
  opening the device node alone did not produce readings; the sensors populated
  after RM/NVML requests. Record when readings were taken relative to the first
  successful RM/NVML query.
- List the verification performed and the hygiene scan results. Review logs,
  commands, and attachments for hostnames, user names, local paths, GPU
  UUIDs, serials, and network addresses before posting.

### Collecting host details

Run the read-only field-report helper to generate a redacted Markdown or JSON
summary (never opens `/dev/nvidia*`, never runs `nvidia-smi`, CUDA, or `sudo`).
It includes GPU PCI IDs, kernel flags, `libcuda` versions, loaded `nvidia_rs`
parameters, read-only `dkms status -m nvdriver` and `/usr/src/nvdriver-*`
presence (flagging possible mixed DKMS and `install.sh` installs), and an
optional filtered `dmesg` excerpt:

```sh
python3 tools/collect_field_report.py
python3 tools/collect_field_report.py --include-dmesg --json
```

Use `--telemetry BDF` to include negotiated PCIe link speed and width from
Linux PCI sysfs. On supported PCIe GV100 devices, this also includes one client
VRAM snapshot and one HBM2 sample. Use the full PCI address from
`python3 tools/nvdriver_status.py --discover`. Repeat the option for additional
devices. By default the report collects no telemetry samples.

```sh
python3 tools/collect_field_report.py --telemetry 0000:04:00.0 --json
```

JSON includes a `telemetry` list with the full BDF and typed samples for each
requested device. Markdown shows the value, unit and state. A cold, unsupported
or interrupted read appears as a gap. A measured zero remains visible.

The report accepts explicitly specified BDFs even when discovery is incomplete.
Discovery returns verified peers alongside permission errors. For an explicit
telemetry read that is denied, the report keeps the `denied` state, a null
value and the symbolic errno in JSON.

For a standalone link reading, use `nvdriver_status.py --pcie-link BDF`.
On an active Quadro GV100 (`0x1dba`) or Tesla V100 PCIe 16 GiB (`0x1db4`)
bound to nvdriver, `nvdriver_status.py --pcie-counters BDF` opens GPU device
nodes through NVML in a worker with a five-second timeout. It samples TX and
RX throughput, the replay counter, and volatile counts of corrected and
uncorrected device-memory ECC errors. Each reading includes its status.
A successful zero is numeric and an unavailable reading is null. A binding
change or resume during sampling invalidates the readings. Throughput
readings use separate NVML sampling windows and describe endpoint traffic.
The field report collects PCIe link state through sysfs only.

### Benchmark results

Use the [driver benchmark guide](DRIVER_BENCHMARK.md) to record a benchmark
with your field report. A single-driver capture is sufficient when you have
no stock baseline.

```sh
python3 tools/driver_bench.py run --llm --out nvdriver.json
python3 tools/driver_bench.py report nvdriver.json --field-report --out-dir share
```

For a paired run, capture both drivers on the same GPU:

```sh
python3 tools/driver_bench.py report stock.json nvdriver.json --field-report --out-dir share
```

Drop `--llm` to skip the roughly 2 GB download and several minutes of extra runtime.
Review the files and paste `field-report-benchmark.md` into the report. Add
the scrubbed `result.json` at the printed path under
`benchmarks/results/<arch>/` so the Benchmark section link resolves. The file
name includes a short digest of the scrubbed result, so keep the printed name.
Regenerate the index with `python3 tools/benchmark_results_table.py`.
[Contribution and privacy details](../benchmarks/results/README.md)

For an inference workload outside `driver_bench.py`, share the harness's raw results after
reviewing them for private data. Record the harness and engine versions, model hash, prompt and
generation lengths, KV-cache format, and whether the cache was cold or warm. Report prefill and
decode rates separately; include time to first token and peak VRAM if measured.

The [GA106 Basalt-Ampere report (#2170)](https://github.com/nvdriver/nvdriver/issues/2170)
records a successful 250,000-input-token run on an RTX 3060 12 GB: 2,460.1
prefill tokens/s, 90.4 decode tokens/s and 101.74 s to first token. The report
does not validate energy use or prolonged stability. The historical stock
run used a different model hash, so the timings do not establish a driver-only performance
difference. For that comparison, repeat both runs with the same model hash and workload settings.

## Reports

Independent installs on real hardware: environment, measurements, and the rough edges hit
along the way. Host identifiers redacted.

## GeForce GTX 1080 Ti (GP102) in a Debian 13 VFIO guest — [#789 retest](https://github.com/nvdriver/nvdriver/issues/789#issuecomment-7532870437)

On a separate bench, the `gp102-1080ti` branch (`c05126d7`) reported 11264 MiB,
passed CUDA copy and kernel round trips, and did not freeze the host during
the reported tests. On that bench, `v0.2.0` exposed neither usable CUDA nor
`nvidia-smi` telemetry, so the original 16 GB reading and host freeze were
not reproduced. This does not establish a fix on the original Proxmox host.

## Quadro K4200 (GK104GL, `10de:11b4`, 4 GiB), bare-metal Ubuntu 26.04.1 LTS kernel `7.0.0-48-generic` (`feat/kepler-gk104`, R470 / CUDA 11.4) — [full report](FIELD-REPORT-quadro-k4200-gk104.md)

Single-card (`N=1`) bare-metal validation notes on development branch `feat/kepler-gk104` (`418b3167`, not yet active on `master`): unmodified R470 `nvidia-smi`, CUDA 11.4 `deviceQuery`/`bandwidthTest`, UVM, and standalone `nvidia_rs_kepler_drm.ko` DP/DVI KMS with hotplug and vblank page flips (all results labeled `[R]`, no VFIO run).

## GeForce RTX 4070 Ti SUPER (AD102, `10de:2689`, 16 GiB), Fedora 43 — [full report](FIELD-REPORT-rtx-4070-ti-super-ad102-fedora.md)

Trial install next to RPM Fusion's 580.178.04 on kernel 7.2.11, with the two Fedora-specific steps it needed.
NVIDIA Container Toolkit 1.20.1 on `nvidia_rs`: Docker with `--gpus`, the `nvidia` runtime and CDI devices, and
rootless Podman, each with CUDA in the container. In a VFIO guest both drivers pass the CUDA smoke suite and
`ga10x_core_parity.py`; the report lists the `nvidia-smi` differences and an idle, load and fan time series.

## GeForce RTX 4090 (AD102, `10de:2684`, 24 GiB), Linux Mint 27, Cinnamon Wayland, `620.85.02` — [full report](FIELD-REPORT-rtx-4090-ad102-620-mint-wayland.md)

On `748c4defeab7`, Stage 1 drove one DisplayPort monitor at 3840×2160 160 Hz. Stage 2 reached
the Cinnamon session target with a black screen. HBR2 ×4 training failed at 3840×2160 60 Hz
with `st=0xffff err=0x80000000` on the initial request and fallback.

## 2× GeForce RTX 5070 Ti (GB203, `10de:2c05`, 16 GiB, ReBAR), VFIO guest, Linux `7.3.8` (`620.85.02` Stage 2) — [full report](FIELD-REPORT-2x-rtx-5070-ti-gb203-vfio-620.md)

Bare `v0.5.0` (`be3dcf1c`) single- and dual-GPU Stage 2 (`nvidia_rs.ko` + `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko`,
zero stock modules) on `620.85.02` GSP-RM and userspace. Passes `0xca7d`/`0xca7e` display init, Vulkan 1.4 3D depth
drawing (`fnv1a=0x49850bc5`, bit-identical to stock), GLES 3.2 FBOs + `eglDupNativeFenceFDANDROID`, bidirectional
cross-GPU `dma-buf` (`card0 ↔ card1`, passing where stock `620.85.02` fails `0x3003`), single-GPU headless `Hyprland`
+ `mpv` (Vulkan & GL) + Xwayland GL 4.6, dual-GPU headless `Hyprland`, NVENC/NVDEC, single-GPU `fbdev=1`, 10/10
single-GPU `nvidia_rs_modeset`/`nvidia_rs_drm` reload endurance cycles (zero VRAM leak; `nvidia_rs.ko` stayed loaded
between cycles), and paired dual-GPU `llama.cpp` CUDA P2P (`smollm2-135m` and `qwen2.5-7b` bit-exact greedy SHA-256 at
parity with stock `620.85.02`, with direct PCIe P2P allreduce/store unlocked). Physical-monitor scanout and hotplug
remain untested in VFIO.

## GeForce RTX 5070 Ti (GB203, `10de:2c05`, 16 GiB), Nobara — [full report](FIELD-REPORT-gb203-5070ti.md)

GSP-RM booted on December 10. A later clean-state run completed NVML queries
and a 1 MiB CUDA allocation and free.
The [December 25 benchmark](FIELD-REPORT-gb203-5070ti.md#benchmark)
includes the stock NVIDIA 590.48.01 baseline on the same card.
The [paired runs of December 26](FIELD-REPORT-gb203-5070ti.md#paired-cuda-runs-2026-12-26)
compare nvdriver with NVIDIA 580.178.04 in CUDA.

## NVIDIA P106-090 (GP106, `10de:1c09`, 6 GiB), CachyOS kernel 7.3.9, `#1483` stack (`2e7cbd78`) — [full report](FIELD-REPORT-p106-090-strata.md)

Strata engine 0.1.89 (Qwen4-35B-A3B Compact, 128K context, int8 KV, MTP, CPU vision) served on `nvidia_rs`
through the namespace launcher, single card: `nvidia-smi` in the namespace, CUDA parity (digests and attributes
equal to stock), 11.34 GiB of pinned host memory, CUDA graphs and 13.6–15.3 tok/s decode. Two and three cards in
one instance hang in bring-up: the CUDA index-0 card takes a PMGR `GET_STATUS` timeout (`0x65`) in both runs.
In the two-card run, stopping the workload also produced `GP107 retirement failed` and required a reboot.

## GeForce GTX 1050 Ti Max-Q (GP107M, `10de:1c8c`), Dell XPS 15 9570 — [#2145](https://github.com/nvdriver/nvdriver/issues/2145)

The bare-metal report on `bbc2e7cb` records diagnostic first-open runs at
`bringup=0` and `bringup=1` with `runtime_engines=0`, followed by clean module
unload and recovery of the stock `580.196.07` desktop. These diagnostic runs
do not establish CUDA workload parity.

## GeForce RTX 2080 Ti (TU102, `10de:1e07`, 22 GiB), VFIO guest, Ubuntu 26.04 kernel 7.0.0-48 (`580.196.07` GSP-RM) ([full report](FIELD-REPORT-rtx-2080ti-tu102-vfio-580-196.md))

Stock `580.196.07` and nvdriver `master` `87f84091` ran in the same guest on the same card, with the same userspace,
firmware and CUDA test binary. With `driver_version=580.196.07` GSP-RM comes up 904 ms after booter-load (result 0) and
BAR1 checks pass. `nvidia-smi -L`, `-q` and `--query-gpu` pass on both arms with identical `-q` counts (0
`Invalid Argument`, 78 `N/A`), and a short CUDA smoke passes on both: 0 vector-add mismatches, H2D/D2H 12.17/13.13 GB/s
against stock 11.96/13.13, D2D 482.7 against 485.1 GB/s. FP32 was not clock-locked and is a sanity check only. Six
optional `RM_CONTROL` queries return non-fatal statuses (`OBJECT_NOT_FOUND`, `NOT_SUPPORTED`, `NOT_READY`) without affecting output. At steady idle both drivers reach P8 (300/405 MHz, 23 °C, idle reason active); nvdriver's higher P0 draw right after load is transient. Teardown is clean (`fwsec-sb` result 0, `booter-unload` WPR2 hi 0) and stock 580.196.07 reloads. No Xid or Oops. Display, repeats and the CUDA Parity Suite were not run.

## GeForce RTX 2080 Ti dual DisplayPort (TU102, `10de:1e07`), bare-metal Nobara — [#2048](https://github.com/nvdriver/nvdriver/issues/2048)

The report records a flip failure on DP-3 and a display-channel stall on
DP-5 on the tested `master` and #1421 builds. In a separate
[locally patched #1421 retest](https://github.com/nvdriver/nvdriver/issues/2048#issuecomment-7886351758),
both connectors passed all 17 DRM checks. That pass applies to the patched build,
not to the original builds or the VFIO comparison above.

## GeForce RTX 2060 Mobile (TU106M, 6 GiB, 256 MiB BAR1), bare-metal hybrid Optimus laptop, Omarchy kernel 7.3.10 (`580.178.04` GSP-RM) — [full report](FIELD-REPORT-rtx2060m-tu106m-optimus.md)

Bare `master` `2442263b` on an Acer Nitro AN515 in Optimus hybrid mode; the Intel UHD 630 iGPU drives the eDP desktop and `nvidia_rs.ko` drives the NVIDIA GPU for compute/render only. Cold GSP-RM `580.178.04` bring-up completes in 0x398 = 920 ms with no #1252 `mbox0 = 0xb` (first bare-metal **mobile** TU106M result); CUDA parity suite passes 37/37 (two identical runs), NVENC/NVDEC functional passes for H.264 and HEVC, 10/10 warm reloads via `tools/dev_reload.sh` (GSP-RM up 0x38e–0x396 = 910–918 ms each), `nvidia-smi`/NVML and hwmon work (5 telemetry fields answer `Invalid Argument` — the documented 620-userspace-vs-580-GSP mismatch), and **S3 suspend/resume works** (full re-init after resume, first mobile-Turing S3 result). The Vulkan probe passes through the 195 compat nodes. A real Proton/DXVK game (Cuphead) shows GPU activity at 40% load, but its window stays black and its frames were not verified: there is no NVIDIA DRM render node (Optimus Stage 1/2 not enabled; Turing display untested on silicon). Stock 620.85.02 userspace coexists with the 580 GSP-RM for all of the above.

## Quadro RTX 4000 Mobile (TU104GLM, 8 GiB), bare-metal hybrid laptop, NixOS 27.05 kernel 7.3.9-xanmod1 (`580.196.07` GSP-RM) — [full report](FIELD-REPORT-quadro-rtx4000-tu104glm-nixos.md)

Bare `master` `f691271c` on a ThinkPad P53 in hybrid mode; the Intel iGPU drives the eDP desktop and
`nvidia_rs.ko` drives the NVIDIA GPU for compute only. Cold GSP-RM `580.196.07` bring-up completes in
`0x4ac` ms with no #1252 `mbox0 = 0xb`; `nvidia-smi`/NVML and hwmon report the GPU, and `cuInit(0)`, vector add,
managed memory, streams, cuBLAS `512x512` SGEMM, pinned copies and `cudaMalloc` up to 6144 MiB pass.
Only `nvidia_rs.ko` is loaded; display/PRIME, NVENC/NVDEC, suspend/resume, clean `rmmod` and the full CUDA
parity suite were not tested.

## RTX 500 Ada Generation Laptop GPU (AD107GLM, 4 GiB), VFIO guests on Ubuntu 24.04, Debian 12 and 13, Fedora 45 and Arch (`580.196.07` GSP-RM) — [full report](FIELD-REPORT-ad107-multi-distro.md)

The same GPU in five distro guests on bare `master` `db694c11`: the module builds and passes `check_kernel_module.py` with gcc 12.2 to 16.2 and kernels 6.1 to 7.3, loads, and `nvidia-smi`, the CUDA parity suite and the quick benchmark pass on all five. The LLM numbers are the same on the four where that step ran (pp512 about 6200 t/s, tg128 105 t/s). Rough edges: `tools/test_kernel_unit.sh` does not compile at that `master` (duplicate `nv_rs_pci_gpu_id` in `tests/kernel-unit/ffi.c`), the cloud images lack the GSP boot firmware, `tools/dev_reload.sh` exits 4 on a fresh install without the udev rule, and on Fedora 45 the `.run` needs `--extract-decompress`. The prebuilt `llama-bench` does not run on Debian 12 (glibc) and needs `openssl3-libs` on Fedora 45.

## GeForce RTX 3090 (GA102, `10de:2204`, 24 GiB), Thunderbolt eGPU, Omarchy kernel 7.3.10 (`580.178.04` GSP-RM, 620.85.02 userspace, `master` `230258ee`): full Vulkan CTS against stock — [full report](FIELD-REPORT-rtx-3090-ga102-full-vulkan-cts.md)

Vulkan CTS 1.4.7.2 `vk-default` on nvdriver and stock 620.85.02 on the same card. Each test was assigned to one of 100 slices, with retries allowed. nvdriver passes 1,187,430 cases; stock passes 1,187,448. Counting failures, crashes and timeouts together, no case fails on stock alone and 29 fail on both. Of the 19 that fail on nvdriver alone:
- 16 are the encode QP feedback gap (#2518);
- 1 also flakes on stock;
- 1 is a 60 s timing edge where stock skips at 59.5 s;
- 1 is the timing-sensitive `device_fault.with_fault_base.async_query`. It passes 7/10 on nvdriver and 10/10 on stock, and stock also fails it when slowed by an ioctl recorder. A traced build showed nvdriver's RC path matches stock in order and content, with the same timeline in passing and failing runs.

The kernel taint value stayed unchanged and every unload was clean. CUDA IPC (30/30) and the external memory, semaphore and fence groups match stock.

## 5× GeForce RTX 3080 Ti Laptop (GA103, `10de:2420`) — [#522 retest](https://github.com/nvdriver/nvdriver/issues/522#issuecomment-7450235329)

On the reporter's patched fork with no other CUDA client active, cyclic peer reads
passed across all five GPUs. On a cross-switch pair, enabling peer access before
allocating also allowed a 128 MiB allocation. When allocations already existed
at peer enable, subsequent allocations still failed (`UVM_MAP_EXTERNAL_ALLOCATION`,
RM status `0x40`). These are fork results for this host; the retest does not
establish upstream support.

## 2× GeForce RTX 3090 (GA102, NV4, 32 GiB BAR1 on `0b`), Linux 7.3.8-1-cachyos (`580.178.04` GSP-RM, bare `master` `2cef8910`) — [full report](FIELD-REPORT-rtx-3090-ga102-nv4-580.md)

Both GA102s on bare metal, stock `nvidia` blacklisted at boot (`module_blacklist`), NV4 bridge attached, explicit `pci_target=0000:0b:00.0,0000:0c:00.0` override (module default `*`), all other module parameters default. Both GPUs bring up GSP-RM 580 (`GSP-RM up` 0b / 0c), `nvidia-smi` lists both (`580.178.04`, 24576 MiB, BDF `0B` / `0C`), and the in-tree CUDA smoke suite passes (`GA10X_CUDA_SMOKE_PASS`: vec-add, atomics, pinned host async, UVM managed, CUDA graph, CUDA VMM, two-process). Peer path: despite the attached NV4 bridge, `can_access_peer` is 0 both ways (all P2P attributes 0) and peer copies run at 6.27–6.34 GB/s — about half the same run's 13.47/13.56 GB/s H2D/D2H controls, i.e. host-staged — against the same pair's stock NV4 baseline of 52.8 / 44–48 GB/s; D2D control 396.7/418.8 GB/s, every row `VERIFY_OK`. No NVIDIA Xid/Oops; PyTorch/NCCL, display and suspend not tested. Capability-off cause split (translating IOMMU vs NVLink training) is open; `iommu=pt` is the next test.

## RTX A5000 Laptop GPU (GA104GLM, `10de:24b6`), bare-metal Fedora Silverblue — [#2355](https://github.com/nvdriver/nvdriver/issues/2355)

On `980e5454` with `580.178.04` firmware and userspace, the reporter saw
repeated GSP-RM control timeouts during an Nsight Systems profiling session.
New NVML and CUDA clients subsequently failed until reboot. The report
does not establish which request caused the stall or compare against stock.

## GeForce RTX 3060 12 GB (GA104, `10de:2487`), VFIO guest, CachyOS kernel 7.3.8 with clang and IBT (`580.196.07` GSP-RM, bare `master` `a7f991b7`) — [full report](FIELD-REPORT-rtx-3060-ga104-vfio.md)

nvdriver and the stock open modules 580.196.07 ran one after the other in the same VM. GSP-RM boots through the bundled
Ga10x booters, `ga10x_cuda_smoke.py` passes 7 of 7 on both drivers and `rmmod` is clean. The aligned ioctl statuses match
stock for `nvidia-smi -L` (38 of 38), `nvidia-smi` (94 of 96) and `cuda_basic.py` (576 of 576); that rate does not cover
the RM statuses embedded in UVM calls. The report lists the payloads that differ, among them the boot-master flag, the
InfoROM ECC answers and the GR context buffer size, without a root cause. There is no HMM, and CUDA sees 9 MiB less VRAM.
Display and graphics were not tested.

## NVIDIA CMP 50HX (TU102-100, 10 GiB, 64 MiB BAR1), CachyOS kernel 7.3.9 (`580.178.04` GSP-RM; bare `master` and #1858) — [full report](FIELD-REPORT-cmp-50hx-tu102.md)

On bare `master` `f0d31766` the R580 firmware boots GSP-RM in 1.19 s and `bar1_identity()` then fails with EINVAL (-22),
because the 64 MiB BAR1 does not reach the 74.375 MiB GSP-RM `heap_base`. The card was booted three times (one bare-master
boot and two boots of the same #1858 module: first bring-up/`nvidia-smi`/CUDA smoke, second CUDA Parity Suite/stress/telemetry).
With the unmerged PR #1858 head (`17b6178b`, merged locally on `f0d31766`) the dynamic BAR1 window is installed and its
loopback check passes (`6a102b1a` / `51de0ba1`); session open,
`nvidia-smi -L` (`GPU 0: NVIDIA CMP 50HX`) and `nvidia-smi --query-gpu` (10240 MiB), `rm_issue_rate`, a CUDA smoke
(`cuInit` 0, `cuCtxCreate_v2` 0) and the in-tree CUDA Parity Suite (`passed: true`, 37/37 checks; all 25 digests equal to stock `620.85.02`, three identical repeats), the in-tree multi-thread stress/leak test (JSON identical to stock) and `nvidia-smi`/`nvidia-smi -q` (telemetry gaps noted: temperature/power-draw/max-clocks `Invalid Argument`, hwmon `nvdriver`) all pass,
teardown is clean (`rmmod` rc=0, no Xid) and stock `620.85.02` restores.
The card's compute speed-select lock was released before boot by a community EFI unlock (outside nvdriver).

## GeForce RTX 3070 LHR (GA104, `10de:2488`, 8 GiB), VFIO guest, Ubuntu kernel 7.0.0-48 (`580.196.07` GSP-RM) — [full report](../reports/rtx-3070-lhr-vfio-cuda-smoke-2026-12-14.md)

Stock 580.196.07 and nvdriver ran in separate guests on the same card. Both pass `ga10x_cuda_smoke.py` and unload cleanly.
A 9B model in Ollama gives identical output bytes on both, with a median warm generation of 71.18 tokens/s on stock and
70.83 on nvdriver (three short runs each). Graphics, display, video engines, long runs and cold POST were not tested.

## 2× Tesla V100-PCIE-16GB, ESXi passthrough — [#650 field report](https://github.com/nvdriver/nvdriver/issues/650)

On the reported two-card setup without NVLink, one GPU showed intermittent
single-bit corruption at boosted GPC clocks. The reporter observed no
corruption during several days of serving with that card at its 555 MHz
boot floor. This was an observation on the tested board and setup, not a
qualification of boosted clocks or a result for other V100 boards.

## Tesla V100-PCIE-16GB, VFIO guest, kernel 6.12.121 — [full report](FIELD-REPORT-v100-pcie.md)

PCIe form factor, not SXM2, on bare `master` `665d159fc`, single session. Seven SIGKILL stress runs of managed and device
memory give 0 faults (no Xid, 0 wrong words). Two-card BAR assignment fails at a 39-bit guest physical width and passes at
40 bits with exact peer-to-peer copies, one run each. On plain `master` without the fault-handling change, the
`uvm_replayable_fault_test` suite fails with Xid 31 `mapped=0`.

## Tesla V100-SXM2-32GB, stock driver baseline (575.57.08), kernel 6.12.113 — [full report](FIELD-REPORT-v100-sxm2-stock-baseline.md)

Stock driver only, for comparison with nvdriver. At idle with GPC 1290 MHz, stock runs XBAR / SYS / NVD at 1237 / 1207 / 1170 MHz with
750 mV commanded. Under load it uses GPC 1530 and 1447 / 1417 / 1372 MHz with 856 to 862 mV. It raises the rail and all
four clocks together. Stock also preempts a compute kernel in the middle: 59 of 59 small kernels of a second process ran
while all 640 blocks of a 3 s kernel were paused, with a median latency of 0.62 ms. The rail is the commanded value, not a
sensor reading. One card, one session.

## GeForce GTX 1080 Ti (GP102, `10de:1b06`), bare-metal openSUSE Tumbleweed, kernel 7.3.6-2-default ([full report](FIELD-REPORT-gtx-1080-ti-gp102-qwen4.md))

One headless 11 GiB card ran Qwen4-35B-A3B with partial CPU offload on the
`gp102-1080ti` development branch (`c2054d72`) and stock `580.178.04`.
The report separates prompt processing from generation at two context settings
and records the different memory clocks. It covers neither display nor current `master`.

## Two GeForce GTX 1080 Ti cards (GP102, `10de:1b06`), bare-metal P8 memory clock ([full report](FIELD-REPORT-gtx-1080-ti-gp102-p8.md))

On both cards, hwmon and `nvidia-smi` reported 1251 MHz on the base of #1820
and 405 MHz on its head. Both builds reported P8. CUDA failed on both builds,
so the test covers idle readback only.

## GeForce GTX 1050 Mobile (GP107M, `10de:1c8d`) — [#1960](https://github.com/nvdriver/nvdriver/issues/1960)

The retest on #332 at `6810aed9` used a local diagnostic change to include
`10de:1c8d` in the four-copy-engine path. CUDA context creation still failed
with an out-of-memory error, and the log recorded `RM_MAP_MEMORY_DMA` status
`0x57`. This result is for the locally modified PR build.

## Tesla P100 PCIe 16 GB, stock driver baseline (580.178.04), kernel 6.8.0-149 — [full report](FIELD-REPORT-tesla-p100-stock-baseline.md)

Stock driver only, for comparison with nvdriver. The report lists the digests that eleven CUDA programs of this repository give
on a P100, CUDA's results and the log lines for nine deliberate errors, and how the ring for replayable page faults behaves:
4608 entries, both pointers wrap there. Stock also preempts a compute kernel in the middle: 56 of 56 small kernels of a second
process ran while all 56 SMs stood still, with a median latency of 0.25 ms. Copy speeds, clocks and power are an orientation
only, because the card sits in a PCIe 3.0 x4 slot. One card, one session.

## V100-SXM2-32GB, Ubuntu 26.04, kernel 7.0.0-44 — [full report](FIELD-REPORT-v100-sxm2.md)

Single card, bare metal, a 251B-class MoE (`IQ3_S`, 84 GiB, ~45 GiB of experts streamed) at
256k context, `--kv k8v4`, 4k-token prompt, warm cache, two to three runs per arm:

| Arm | decode tok/s | prefill tok/s |
|---|---|---|
| stock `580.178.04`, experts resident | 44.42 | 798.5 |
| `nvidia_rs`, resident, HBM 1107 | 43.72 / 41.98 | 815.3 / 818.4 |
| stock, paging | 23.74 / 22.68 | 133.3 / 264.7 |
| `nvidia_rs`, paging | 21.93 / 22.67 / 22.50 | 266.6 / 274.0 / 275.2 |

**The workload's memory strategy dominates the driver.** Paging versus resident is worth
~1.9x decode and ~3x prefill; the driver stays inside the noise band in both strategies, and
the only lever with a consistent sign is the HBM unlock (~5%, resident arm).

**Clock behaviour.** Under load stock holds **1530 MHz at 100% utilisation** and `nvidia_rs`
holds **1290 MHz** — the driver is 19% lower and still lands within noise, so SM clock is not
the binding constraint here. 1290 is a ceiling, not a choice: above `v100_p0_gpc_ndiv=172` the
divider needs `v100_p0_volt_uv`, and every `RM_PMU_UNIT_VOLT` RPC answers
`NV_ERR_NOT_SUPPORTED` because the PMU task stack (`VFE -> THERM -> VOLT -> ...`) is never
executed. `PMGR_LOAD` on the same path returns `0x0`, so the transport is fine and this is a
missing-prerequisite problem, not a payload one.

The report also covers the two installer gaps this install exposed (both since fixed upstream),
the flaky first start after boot, `power.draw` reading `N/A`, and the empty process table
(since wired for Pre-GSP in `#354`; `utilization.gpu` does work — it tracks load correctly;
an earlier note claiming otherwise was sampled during model load).

## RTX A4500 (GA102GL, 20 GB), NixOS 27.05, kernel 7.3.6 — [full report](FIELD-REPORT-rtx-a4500-ga102gl.md)

Single card, bare metal (`#504`), tested on default `ga10x_gsp=1` with `580.178.04` GSP firmware
and `580.178.04` userspace (`runtime_engines=1`), against stock `620.73.04` with the same
`llama.cpp` binary (`ee4671584`) and GGUF weights (`-ngl 99 -r 3 -fa on -b 4096 -ub 2048`):

| Model | KV | Test | Stock `620.73.04` | `nvidia_rs` (`580.178.04`) |
|---|---|---|---:|---:|
| Qwen3.8-27B UD-Q3_K_XL (12.23 GiB) | `q4_0` | pp512 / tg128 | 1038.42 / 32.31 t/s | 1064.87 / 32.73 t/s |
| Qwen3.8-27B UD-Q3_K_XL (12.23 GiB) | `q4_0` | pp4096 / tg128 | 1033.17 / 31.54 t/s | 1061.39 / 32.24 t/s |
| gemma-4-26B-A4B IQ4_NL (12.66 GiB) | `q8_0` | pp512 / tg128 | 3454.47 / 104.28 t/s | 3497.15 / 105.09 t/s |

GSP-RM booted in 1.75 s (`20470 MiB` FB, `nvidia-smi`, `hwmon`, and CUDA Driver API all passed)
and unloaded cleanly (`fwsec-sb` + `booter-unload`, `WPR2 hi=0`). The report also documents two
edge cases: R620 userspace controls returning `0x1f` against 580.178.04 GSP-RM (`cuInit=100`),
and `ga10x_gsp=0` + `gsp_abi=620` timing out on `620.73.04/gsp_ga10x.bin`.

<a id="rtx-4070-super-ad104"></a>

## GeForce RTX 4070 SUPER (AD104, `10de:2783`, 12 GiB), bare metal, Ubuntu 26.04.1 kernel 7.0.0-48 (`580.178.04` GSP-RM, `master` `6b5e116c`) — [full report](https://github.com/nvdriver/nvdriver/issues/1616#issuecomment-8048652202)

Community report from [#1364](https://github.com/nvdriver/nvdriver/issues/1364). The stock reference is `580.196.07` on the same machine's normal install, so
the two sides use different R580 releases. First open, `nvidia-smi`, the CUDA parity suite (37/37, all digests identical
to stock), two `llama.cpp` models (identical greedy output) and H.264/HEVC/AV1 NVENC/NVDEC (identical streams and frames)
passed, with speed on par with stock and no Xid. `total_mem` is 11705 MiB against 11871 MiB on stock.

Not tested: display on `nvidia_rs`, Vulkan, suspend/resume, module unload/reload and long load. In
[another report](https://github.com/nvdriver/nvdriver/issues/1364#issuecomment-7820646186), the same model with `580.196.07` first failed at the BAR1 check
and reached a desktop only with a stack of local patches on an earlier `master`.

## RTX 4070 Laptop (AD106M, 8 GiB), Ubuntu kernel 7.0.0-48 — [full report](FIELD-REPORT-rtx-4070-mobile-ad106.md)

Hybrid laptop (`amdgpu` desktop, NVIDIA compute + HDMI), VFIO VM and bare metal, against stock `580.178.04`:
CUDA parity, workload matrix, NVDEC and C hardware tests match stock; NVENC 12/12 sessions vs stock 8/12; cold CUDA
process ~0.28 s vs ~2.15 s; offsets `+200/+2000` give +12.8% triad. Not reproduced: `disable_cuda_p2` shows no
steady-state gain, `unlock_ada_tensor` is refused (`plm=0xffffff8f`), `gpu-unlock` has no `0x2860` recipe. Found:
`+400/+4000` offsets accepted unchanged then CUDA 700 (bounds not measured), `desktop_drm_smoke` 17/19, ~184 MiB less
VRAM, occasional D2D dip.

## GeForce RTX 4090 (AD102, 24 GB), Void Linux, kernel 7.3.1 — [full report](FIELD-REPORT-rtx-4090-ad102-615.md)

Single card, bare metal, display GPU, on the GMCAPI path with GSP-RM 615.71.09 and the installed 615.71.09 stack, on
`master` plus open PRs (listed in the report). With the 615 userspace the CUDA parity suite passes with every digest
equal to stock 615; in the trial's `perf` steps FP16 GEMM measured 169.7–172.4 TFLOPS against 170–173 on stock.
Stage 1 (`nvidia_rs` + modeset bridge + stock 615 `nvidia-modeset`/`nvidia-drm`) runs Xorg with the stock DDX on three
1080p monitors at 144 Hz with vsync, sddm and an Openbox session, OpenGL 4.6 as a normal user, Vulkan (`vkcube`, a
game under Proton for ~30 min) and `hwmon` from the RUSD buffer. Still open: `cuInit` 999 in the desktop
configuration, VDPAU and one Vulkan client (`libplacebo`).

## GeForce RTX 4090 (AD102, 24 GB), Void Linux, kernel 7.3.1, second round — [full report](FIELD-REPORT-rtx-4090-ad102-615-2.md)

The same machine on 2026-12-27, on an integration tree: `master` plus open PRs and work not proposed yet (HMM range
policies, GSP-RM sleep on the GMCAPI path; the report lists all of it), against stock 615.71.09. The CUDA parity suite
passes with all 28 digests equal to stock. The Stage 1 desktop passes 25 of 25 checks, now with CUDA beside it, DPMS and
a monitor switched off and on. A CUDA process with an illegal write, and the processes after it, make the same 1162
ioctls as under stock, with the same order, return codes and RM statuses. GSP-RM saves itself, is unloaded and resumes
(self-test). HMM (faults on `malloc()` memory, prefetch, advise) gives correct data, but fault service is slower than on
stock. Where the pages are is as on stock only with migration off, the default: with it on, GPU-written and prefetched
pages move to video memory, while stock kept them in system memory on this machine. A GPU removal under an open DRM
client is clean with the native modules. Not tried: a Stage 2 desktop and system suspend.

## GeForce GTX 750 Ti (GM107), Debian kernel 6.12 — [full report](FIELD-REPORT-gm107-750ti-big-pages.md)

A controlled A/B of two nvdriver builds that differ only in SAFry76's 128 KiB big-page commit (`44b9f43b`), on one
GTX 750 Ti at its boot clock. This is not a comparison with the stock driver. With big pages, sparse reads at 4 KiB
stride are about 96× to 154× faster (medians of 5 samples). At 128 KiB stride the gain is about 148× over 1 GiB.
(The report's "about 1.6×" over 64 MiB is not established as a big-page effect: that measurement was dominated
by per-launch overhead, and why the two values differed is not known. See the
[stride-sweep report](FIELD-REPORT-gm107-750ti-stride-sweep.md), which maps 139 span and stride pairs on the same
card.) Contiguous reads and compute are unchanged. A stock run at stock's own (higher) clocks is included as
an unmatched reference: its sparse-read rates are in the big-page regime. llama.cpp generation is
about 15% faster in single runs, with identical greedy output. There were no faults in either arm.

## GeForce GTX 750 Ti (GM107), 128 KiB big pages: sparse-read sweep — [full report](FIELD-REPORT-gm107-750ti-stride-sweep.md)

**64× to 232× higher sparse-read throughput in 55 of 139 tested span and stride combinations, with matched measured
SM clocks.**

[![Speedup of the build with 128 KiB big pages over the build without, by allocation span and access stride, GTX 750 Ti](assets/gm107-750ti-stride-sweep-speedup.png)](FIELD-REPORT-gm107-750ti-stride-sweep.md)

Two nvdriver builds that differ only in SAFry76's 128 KiB big-page commit (`44b9f43b`), on one GTX 750 Ti, both at
a measured SM clock of 404.5 MHz. The 55 combinations are those with a span of 64 MiB or more and 1,024 or more
distinct addresses per launch. Outside them, from 32 MiB up, the two builds agree within 4.5 %. Every repetition
is checksum-verified. This is sparse-read throughput in that region; it is not a general memory-performance figure
and not a comparison with the stock driver.

## GeForce RTX 4090 (AD102, 24 GB), Linux 7.3.6 (`620.85.02` Parity & Ada `D2b-v5`) — [full report](FIELD-REPORT-rtx-4090-ad102-620-parity.md)

Single card, bare metal (`AMD Ryzen 7 5800X`), on the stacked Wave 13 integration branch (`feat/wave13-full-parity` @ `0f8fbb32`: `master` plus the open Wave 13, Ada Display, and Stage 3/4 PRs listed in the report, not bare `master` alone), paired against True Locked-Stock `620.85.02` (`ss0=0x0`, symmetric
thermal equalization `<= 38.5 °C`). Across 61 benchmarks (PyTorch/cuBLAS/cuDNN, CUDA bandwidth/launch/API/UVM,
Vulkan 1.4, and NVENC/NVDEC), `nvidia_rs` Wave 13 R9 matches or beats Stock on **`49/61` (`80.3%`)** and lands
within `>= 98%` on **`54/61`**, cutting aggregate kernel time across four `ioctl_time.so` profiles by **`-754.904 ms`
(`-23.3%`)** with `0` Xids. Standalone `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko` (`D2b-v5`) restores a dual-head
Wayland desktop (`2560x1440@144Hz` + `3840x2160@239.99Hz` `2Heads1OR` DP 1.4a DSC, `10bpc` HDR10, dynamic VRR) with
zero flip failures. Still open: pageable H2D/D2H throughput (`11.66`/`7.17` vs `14.05`/`8.69 GB/s`) due to `attr 88`
(Linux HMM/SVM gap).

## GeForce RTX 4090 (AD102, 24 GB), Linux 7.3.6-17 (`620.85.02` Wave 19 R13.2 Zero-Load Paired & Cold-Boot Display) — [full report](FIELD-REPORT-rtx-4090-ad102-620-r13-2.md)

Follow-up bare-metal Run `097` on the stacked Wave 19 R13.2 integration branch (`feat/wave13-r13-perf` @ `bdc95f85`: `master` plus the open prerequisite and Wave 19 follow-up PRs listed in the report, not bare `master` alone): fresh cold boot straight into R13.2 (`NVRS_BOOT_OK`), followed by a zero-load (`1m load <= 0.35`, `0` compile procs, `fbdev=0`, no `drop_caches=3`) same-session `3×`-per-arm paired benchmark against Stock `620.85.02` (`unlock_ada_tensor=0`). Matches or beats Paired Stock on **`45/61` (`73.8%`)** and lands `>= 98%` on **`52/61`** (**`127.69%`** geomean, **`131.32%`** excl. 2 zero-ioctl userspace loops, **`101.53%`** median ratio; **`52/61 >= 100%`** vs. archived `083` Stock where Paired Stock itself is `49/61 >= 100%`), sweeping Vulkan+NVENC+NVDEC (`8/8`), UVM/Managed (`6/6`), Alloc/Reg/Ctx (`11/11`), and small pinned H2D/D2H (`6/6`), while cutting 4-profile `ioctl_time.so` total to **`2,239.393 ms`** vs. **`3,169.448 ms`** (**`-930.055 ms`**, **`1.415×` faster**). DRM refcount-leak fix verified (`nvidia_rs_drm refcnt=0` on iter 1) alongside `6/6` dual-display verification (`4K@240` `10bpc` DSC `2Heads1OR` + `1440p@144`, DPMS `D3 -> D0`, Order-B simultaneous commit) with `0` Xids and `tainted=12288`. Below-100% metrics (`16/61`, all itemized in the report): 2 zero-ioctl userspace loops (tied Stock on S3), `d2h_pageable_gbs` (`86.51%`, `attr 88 = 0`), `cuda_bw` pinned S3 variance (`94.9%–97.3%`), event-sync (`+0.21–0.80 us`), and 7 metrics within `98.98%–99.98%`.

## GeForce RTX 2070 (TU106, 8 GiB, 256 MiB BAR1), Debian 13 Linux 6.12.121 (`580.178.04` GSP-RM & `C57D`/`C57E` Display) — [full report](FIELD-REPORT-rtx-2070-tu106-580-display-compute.md)

Single card, bare metal (PCIe Gen3 x8), on a stacked Turing integration branch (`fc485e85`: `master` plus open PRs
`#1204`, `#1205`, `#1227`, `#1230`, `#1232`, `#1233`, `#1241`, `#1309`, Turing display `#1421`, CE scrubber draft
`#932`/local, and local D3 desktop WSI work — not bare `master` alone), compared against the same physical card on
installed Stock `550.163.01`. Matches or beats Stock on **`20/25` (`80.0%`)** paired compute, CUDA API, VMM, and
production metrics (`8,606.7 GFLOP/s` FP32 FMA `+35.6%`, `61.3–62.8 tok/s` warm `Ollama qwen3:8b`, `301–317 fps` 4K
HDR10 `tonemap_cuda -> h264_nvenc`, active `COPY2` `0xc5b5` CE scrubber with `0` leaked words across 2× `7.65 GiB`
`SIGKILL` tests). Standalone `nvidia_rs_modeset.ko` + `nvidia_rs_drm.ko` (`C57D`/`C57E`) drives `DP-4` across Head 0
and Head 1 (`1080p@120Hz`, `1440p@100Hz`), `64x64`/`256x256` HW cursor, dynamic VRR toggle, `CTM`/`GAMMA`/`DEGAMMA`,
isolated `Xorg :2`, bit-exact Vulkan 1.4.312 3D + `vkcube` X11 WSI, and OpenGL 4.6.0 / EGL 1.5 GBM 3D + PRIME exports
with `0` Xids. Caveats: Stock reference used `550.163.01` vs `580.178.04` on `nvidia_rs`; `cuCtxCreate` reuse
(`77.35` vs `62.89 ms`) and kernel launch enqueue/stream (`2.09`/`1.966` vs `1.95`/`1.89 µs`) trail stock; fresh
1 GiB `COPY2` CE scrub is `24.52 ms` (no separate fresh-allocation stock number recorded; clean reuse-pool 1 GiB
allocation is `89.5 µs` vs `162 µs` stock).

## GeForce RTX 2070 (TU106, 8 GiB, 256 MiB BAR1), Debian 13 Linux 6.12.121 (`580.178.04` Wave 19 R13.2 90-Metric Paired & Display) — [full report](FIELD-REPORT-rtx-2070-tu106-580-r13-2.md)

Follow-up bare-metal Run `098` on the stacked Wave 19 R13.2 integration branch (`feat/wave13-r13-perf` @ `bdc95f85` + minimal 4-file TU106 `C57D`/BAR1/Linux-6.12 overlay, not bare `master` alone; `check_kernel_module.py` PASS `largest_stack=1008 B`), paired `3×`-per-arm against host-installed Stock `550.163.01` on the same card (`580.178.04` GSP-RM + userspace on `nvidia_rs`). Matches or beats Paired Stock on **`60/90` (`66.7%`)** metrics (`71/90 >= 98%`, median **`102.90%`**, all-90 geomean **`105.09%`**; **`60/85`** and **`142.71%`** geomean excluding the 5 observed `256 MiB` managed-memory losses against Stock `550.163.01`), sweeping Vulkan+Media (`10/10`), SM 7.5 raw compute (`3/3`), CUDA PCIe BW (`7/7`), and PyTorch compute/training (`6/6`), with `1.237×` faster 3-profile `ioctl_time.so` (`973.812` vs `1,204.919 ms`; `api_bench` `+844.4 ms` driven by `nvidia-uvm mmap0` `+762.3 ms` and `nvidia-uvm 0x1c` `+129.1 ms`, partially offset by faster RM/UVM ioctls). Over prior `v4` (`fc485e85`): `vmm_e_hostreg_pin` `2.26×`, `vmm_c_scatter` `2.09×`, `ctx_create` `77.35 -> 65.43 ms` (`1.18×`, tying Stock), `+24 MiB` usable VRAM (`7,923 MiB`), warm `Ollama qwen3:8b` `60.97 tok/s` (`+16.2%` vs Stock), warm 4K HDR10 `150f` `0.65 s` (`7.51×` RT) / `600f` `324 fps` (`10.8×` RT), and pre-/post-Stock `C57D`/`C57E` display PASS with **`0` `-EBUSY`**, `nvidia_rs_drm refcnt=0`, `0` Xids, and `tainted=12289`. Caveats: Stock baseline is `550.163.01` (`1410 MHz` GPC) vs `580.178.04` (`1890–1905 MHz`), host background load `~6`, and all `30/90` sub-100% metrics (5 observed `256 MiB` managed losses vs. Stock `550`, `memalloc_64m` `7.44%`, 13 moderate, 11 near-parity) are itemized in the report.

## GeForce GTX 1650 Mobile / Max-Q (TU117M, `10de:1f9d`), bare-metal Arch Linux — [#2167](https://github.com/nvdriver/nvdriver/issues/2167)

On `2cef8910` with `580.178.04` GSP-RM firmware and `620.85.02` userspace,
the CUDA smoke test passed all seven checks, and the Vulkan render-node smoke
test matched stock. Separately, `vulkaninfo --summary` hit an error querying
display properties and segfaulted on the hybrid laptop with the iGPU driving
the display.

## GeForce GTX 1650 (TU117, 4 GiB, 256 MiB BAR1), VFIO guest, Ubuntu 24.04 kernel 6.8 (`580.178.04` & `580.196.07` GSP-RM) — [full report](FIELD-REPORT-gtx1650-tu117-vfio.md)

Single card in a Proxmox VFIO guest on bare `master` `c27a1d48` (no PRs stacked), compared against the stock open
kernel module on the same VM and card for both GSP-RM releases. Cold and warm bring-up, 10/10 warm reloads, hard-stop
recovery via FLR, and clean `rmmod` every time. **`25/25`** CUDA Parity Suite digests match stock on both releases,
H.264/HEVC NVENC/NVDEC functional checks pass on both drivers, and compute and memory bandwidth are at parity with launch latency
`7–10%` higher. Rough edges: CPU maps above the 256 MiB BAR1 window are refused (`RM_MAP_MEMORY` `0x1f`), which
fails a 3rd `cuCtxCreate` in one process (on master `ac1dd0bb` the 2nd fails for about 3 s after a large `cuMemFree`, #1577),
and a single NVENC session once another process holds 100 MiB; fresh `cuMemAlloc` ran about `14 s/GiB` under the global RM lock until
the CE scrubber (#932, #1579), and on master `ac1dd0bb` 3 GiB takes `26 ms` (stock `26-28 ms`) with clean zero checks and no stall of other clients; injected MMU faults produce no stock-format `NVRM: Xid`
line; `total_mem` is `123.75 MiB` above stock; CUDA MPS clients fail (#1625); and on `2294243b`, setting a display mode with `nvidia_rs_drm modeset=1` corrupts guest kernel memory ([#1612 report](https://github.com/nvdriver/nvdriver/issues/1612#issuecomment-7728936661)).

## GeForce RTX 2060 SUPER (TU106, 8 GiB, 256 MiB BAR1), VFIO guest from a Ubuntu 24.04 live USB, kernel 6.8 (`580.178.04` GSP-RM) — [full report](FIELD-REPORT-rtx2060super-tu106-vfio.md)

Single display card in a disposable `tools/vm/run_vfio_guest.py` guest on bare `master` `0ec167a0` (no PRs stacked),
host booted from a live USB stick. Clean GSP-RM boot and unload on every run that reached the GPU, `nvidia-smi` works, and the CUDA Parity
Suite passes **`37/37`** with current CUDA 12 libraries; all digests equal a paired stock
580.178.04 run on the same card (`total_mem` and `pageable_memory_access` differ). With Ubuntu's CUDA `12.0.1` libraries a second context failed every
time after two `RM_MAP_MEMORY` `0x1f` maps outside the static 256 MiB BAR1 window (#1577).
One later run on `master` `27e8a7b7` did not reproduce it, and `total_mem` was then 256 KiB below stock's.
A 2026-12-29 bare-metal addendum observes `P8` in 49/49 samples over 12 minutes of KDE Plasma Wayland desktop idle on stock `620.85.02` (SM 375–540 MHz, 19.85–20.90 W); it is not an nvdriver run.

## RTX 500 Ada Generation Laptop GPU (AD107GLM, 4 GiB), VFIO guest on a laptop host, Ubuntu 24.04 kernel 6.8 (`580.196.07` GSP-RM) — [full report](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md)

Compute/encode-only dGPU (every connector is wired to the Intel iGPU, no MUX) passed through to a QEMU guest on bare
`master` `d801036d`. With the Ada boot ucode extracted by `tools/extract_gsp_boot_ucode.py --chip ad102`, GSP-RM
`580.196.07` comes up about 1 s after booter-load; `nvidia-smi`, the CUDA parity suite (cuBLAS tensor, cuFFT,
cuSPARSE, cuSOLVER, NVRTC, VMM, IPC) and smoke pass, 10/10 reloads run a full booter-unload (#720 not reproduced),
NVENC runs 12/12 concurrent sessions and H.264/HEVC/AV1 through ffmpeg, and GSP-RM `615.71.09` also runs CUDA.
Rough edges: no `/dev/nvidiactl` without the udev rule and `nvdriver-devnodes.service`, the first power sample after
load reads `590.01 W` (stock does the same on AD107GLM, NVIDIA/open-gpu-kernel-modules#1237) and `power.limit` reads N/A. On `2294243b`, the NVIDIA Vulkan ICD needs `libEGL.so.1` (`libegl1`) in the guest, after which Vulkan matches stock ([#1425 report](https://github.com/nvdriver/nvdriver/issues/1425#issuecomment-7729084159)),
CUDA MPS clients fail because `MPS_COMPUTE` (`0x900e`) is not supported (#1625). CUDA fault kernels (`trap`, `brkpt`, misaligned load) hung on `master` before #1542. The parity suite's sm_70 cubin has no Ada code, so it needs a replacement such as PTX.

## Headless GeForce GTX 1080 FE (GP104, `10de:1b80`), Intel iGPU primary — [#172 report](https://github.com/nvdriver/nvdriver/issues/172#issuecomment-7772856730)

With `580.196.11` userspace, `vulkaninfo --summary` enumerated the GTX 1080
under stock but returned `ERROR_INITIALIZATION_FAILED` on nvdriver
`db694c11` through the RMAPI namespace launcher. This was an enumeration
test on a GTX 1080, not a render-offload result for a mining SKU.
