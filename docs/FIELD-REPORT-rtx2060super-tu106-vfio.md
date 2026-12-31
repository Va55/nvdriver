# Field report: GeForce RTX 2060 SUPER (TU106, 8 GiB, 256 MiB BAR1) in a VFIO guest, Ubuntu 24.04 live kernel 6.8: GSP-RM `580.178.04` on bare `master`

Status: **observed on physical silicon, 2026-12-18 and 2026-12-22.** The results are from the first session, on bare `master` `0ec167a0` with no PRs stacked, unless a section says otherwise. The 2026-12-22 session used `master` `27e8a7b7` for 580.178.04 and the open #1940 stack for 620.73.04; [its section](#2026-12-22-re-run-total_mem-on-58017804-and-6207304-and-1577-with-ubuntus-libraries-o) names the build of each run.

**Addendum 2026-12-29.** A bare-metal Gentoo desktop run on stock `620.85.02` adds the card's first idle/P8 time series (`[T]`); see [the idle addendum](#2026-12-29-addendum-stock-6208502-desktop-idle-on-tu106-t).

The host ran from a Ubuntu live USB stick for the earlier sessions (2026-12-18, 2026-12-22): nothing was installed on the machine's own disks. Every hardware run went through `tools/vm/run_vfio_guest.py`, so a driver fault could only take down the disposable guest.

The 2026-12-29 addendum is a bare-metal Gentoo desktop run on stock `620.85.02` (GSP `620.85.02`, persistence mode off), KDE Plasma Wayland on this card; `kwin_wayland` was the only remaining GPU client. This addendum is separate from the earlier VFIO guest sessions and is not an nvdriver run.

**Corrected 2026-12-22.** The first version of this report said that stock was never run on this card, and listed run 4 as a second passing nvdriver run. Run 4 was the stock 580.178.04 driver. nvdriver therefore has two passing runs (3 and 5), not three, and there is a paired stock baseline, now in [its own section](#paired-stock-58017804-baseline-o).

`[O]` = observed on this hardware. `[T]` = stock driver observed on this hardware. `[A]` = derived from source, recorded data or arithmetic, not measured here.

Redacted: hostnames, user names, LAN addresses, GPU UUID.

### GPU, PCI ID, VBIOS & VRAM
- MSI GeForce RTX 2060 SUPER (TU106, `10de:1f06`, subsystem `1462:c757`, rev a1), `PMC_BOOT_0 166000a1`, 8 GiB GDDR6.
- VBIOS `90.06.4C.00.1D`, build date 07/26/19.
- PCI functions:
  - `.0` GPU;
  - `.1` HDA `10de:10f9`;
  - `.2` USB 3.1 `10de:1ada`;
  - `.3` UCSI `10de:1adb`.
  - The four share one IOMMU group with nothing else in it.
- BAR0 16 MiB, **BAR1 256 MiB**, BAR3 32 MiB.
- 256 MiB is also the largest BAR1 size the Resizable BAR capability offers (64/128/256 MB), so BAR1 is much shorter than video memory whatever the BIOS setting.

### Test environment
- Host: AMD Ryzen 7 3700X on an MSI X470 Gaming Plus Max (BIOS `H.L1`), 32 GiB.
- Host OS: Ubuntu 24.04.1 desktop live image, kernel `6.8.0-41-generic`. AMD-Vi on with the default kernel command line, Secure Boot off.
- The GPU drove the host's only monitor (`nouveau`) until the run. The desktop was then stopped and all four functions were bound to `vfio-pci` by the runner.
- The runner's guest boots the host kernel, with the host `/usr` and the checkout read-only over 9p.
- Every run used `NV_RS_VM_RAM_MB=8192 python3 tools/vm/run_vfio_guest.py --bdf 0000:27:00.0 --driver rust --rombar-off --timeout 600` (run 4: `--driver stock --stock-kmods-dir ... --expect-stock-version 580.178.04` in place of `--driver rust`) with its own fresh `--out-dir` and an explicit `--cmd`. The guest commands, by run number in the table below:
  - Runs 2 and 9 (PTX, no extra libraries on `LD_LIBRARY_PATH`):
    `timeout 30 nvidia-smi; echo NVSMI_RC=$?; timeout 180 /repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.ptx "$GPU_BDF"; echo SUITE_RC=$?`
    Run 2 used `timeout 120` for the suite, and run 9 had no `echo` markers.
  - Runs 6, 7 and 8 (cubin): exactly the command above, with `native_hello.sm70.cubin` in place of `native_hello.ptx`.
  - Runs 3 and 4 (PTX, pip libraries):
    `export LD_LIBRARY_PATH=$(ls -d /repo/target/cu12libs/nvidia/*/lib | tr "\n" ":"); timeout 30 nvidia-smi -q -d CLOCK,POWER,TEMPERATURE,MEMORY | head -60; echo NVSMI_RC=$?; timeout 180 /repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.ptx "$GPU_BDF"; echo SUITE_RC=$?`
  - Run 5 (cubin, pip libraries): the same `export LD_LIBRARY_PATH=...` prefix, then `timeout 30 nvidia-smi; timeout 180 /repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.sm70.cubin "$GPU_BDF"`.
  - The two kernel files:
    - `target/hardware-hello/native_hello.sm70.cubin` is a copy of the tracked `reports/checkpoints/native-hello-baseline-2da2fe783377/target/hardware-hello/native_hello.sm70.cubin`. No `nvcc` was installed.
    - `target/hardware-hello/native_hello.ptx` is a 732-byte PTX file (`.version 6.0`, `.target sm_70`, entry `native_hello`) written for these runs. It is not in the tree.
  - `target/cu12libs` holds the pip wheels listed below. Their `*.dist-info` directories are in it.
  - Both kernel files and `target/cu12libs` are git-ignored (`/target/`).
    - The runner digests `target/hardware-hello` as an ignored input. The passing run 5 has `ignored_inputs["target/hardware-hello"]` `129f565a296f695778c741148f7c3fb3031f9f737a2d6afb17cb923527e90616`.
    - `target/cu12libs` is not fingerprinted by the runner.
- nvdriver reports `ga10x: sysinfo (hypervisor, passthru, ...) 3 1 ...` (detected automatically).
- The host kernel's taint stayed at its boot value for the whole session: `4097`, from the live image's ZFS modules. No new bit was set.

### Distro, kernel, rustc, userspace & nvdriver commit
- Build on the host: gcc 13.3.0 (the kernel was built with gcc 13.2.0), rustc 1.100.0 from `rust-toolchain.toml`.
- nvdriver: bare `master` **`0ec167a0`**, clean checkout.
  - `nvidia_rs.ko` sha256 `a14ff8d16eb1ceece37cef2963874a06cf3162baf68559ac0f10e6b2b8d434fb`.
  - `make modules` passed `tools/check_kernel_module.py`, with `largest_stack` 1016.
  - `run_vfio_guest.py --self-check` passed.
- Offline gate: `sh tools/validate_all.sh --offline` on the same commit, in a Debian 13 container on the same machine. Every step passed or skipped, `tests passed 3373 failed 0`, including `modules` and the QEMU EDU `guest` / `guest_iommu` steps (TCG). Two exceptions failed only because the gate ran inside a container:
  - `test_bind_dev_nodes` and `test_selected_device_aliases` (the fix is proposed in #1928).
  - The live step was not run (`--offline`).
- Userspace and GSP-RM: NVIDIA `NVIDIA-Linux-x86_64-580.178.04.run`, sha256 `5975a86ee45bffcb626f51ae33d1169b108186a2ea47ad651e72f13fa4b6d6f9` (the value pinned in `tools/ada_single_gpu_trial.sh`).
  - Only these files were copied to the host:
    - `libcuda`, `libnvidia-ml`, `libnvidia-ptxjitcompiler`, `libnvidia-nvvm` and `libnvidia-gpucomp`;
    - `nvidia-smi`;
    - `firmware/gsp_tu10x.bin`, to `/usr/lib/firmware/nvidia/580.178.04/`.
  - No NVIDIA kernel module was installed on the host. For run 4, the open kernel modules of the same package (`kernel-open/`) were built for the host kernel and loaded in the guest only: `nvidia.ko` sha256 `7dbc3f72abcdfe8c0b7cbf44eeb397d336b45995387e8993a8c9247f125ac8ca`, `nvidia-uvm.ko` sha256 `2639ad3d6690ad1710920a9b45a0f6dc74b4aa6597e87d3136fb70edb7bae74a`.
- CUDA 12 libraries for the parity suite, from one of two sources:
  - pip wheels on `LD_LIBRARY_PATH`: cuBLAS `12.9.3.13`, cuFFT `11.4.1.4`, cuRAND `10.3.10.19`, cuSOLVER `11.7.5.82`, cuSPARSE `12.5.10.65`, NVRTC and nvJitLink `12.9.86`;
  - Ubuntu's `libcublas12` and related packages from `noble`: CUDA `12.0.1`, cuBLAS `12.0.2.224`.
- Stock baseline: run 4, on the same card, host session, guest command and libraries as run 3.

### Milestones reached `[O]`
- [x] Module loads and binds the GPU in the guest; first-open bring-up completes.
- [x] GSP-RM boots: `fwsec-frts` result 0, `booter-load`, then `GSP-RM up` 1269 ms later (`0x4f5`).
- [x] BAR1 self-check passes (`window->BAR1, BAR1->window` both equal the expected words).
- [x] `nvidia-smi` works: `NVIDIA GeForce RTX 2060 ...`, 8192 MiB, P0, 24-25 W of 184 W, 35-37 C.
- [x] CUDA Parity Suite: **37/37** checks with the pip CUDA 12.9 libraries.
- [x] Clean unbind and `rmmod` on every nvdriver run that reached the hardware: `rmmod_ok` and `clean_unload` true, `fwsec-sb` result 0, `booter-unload` result 0 with WPR2 hi 0.

### Bring-up excerpt (passing run) `[O]`
```
ga10x: PMC_BOOT_0, GFW boot, WPR2 hi, GSP debug fuse 166000a1 3ff 0 1
ga10x: VBIOS: image0, image 0xe0 at, FWSEC V2 desc, IMEM bytes ec00 1fc00 3e1f8 9a00
ga10x: gsp_ga10x.bin: .fwimage bytes, pages, table pages, signature bytes 1d0eea0 1d0f f 1000
ga10x: sysinfo (hypervisor, passthru, fhb vid:did, up_aspm_dis) 3 1 808629c0 0
ga10x: WPR2: start, heap, ELF, FRTS 1f7600000 1f7700000 1fe0f0000 1ffe00000
ga10x: fwsec-frts: result, error, WPR2 lo, hi 0 0 1ffe000 1ffee00
ga10x: booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000
ga10x: GSP-RM up: ms after booter-load, result 4f5 0 0 0
ga10x: static info: FB length, heap base, limit, BAR1 root 200000000 1fc0000 1f3d6ffff 1f7454000
ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 10000000 61fe000 61fd000 1f7454000
ga10x: CE scrubber active (engine, class, chid, token) b c5b5 8 80008
...
ga10x: fwsec-sb: result, status 0 0 0 0
ga10x: booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0
```

### All runs of the first session `[O]`
Nine runs on the same card and host session: eight with the same `nvidia_rs.ko`, and run 4 with stock 580.178.04. Four were made from a second agent session on the same host before the others.

| Run | CUDA libs | Kernel arg | Result |
|---|---|---|---|
| 1 | none | ptx | runner error before boot: the QEMU CPU model was misconfigured (`unable to find CPU model '8'`); nothing reached the GPU |
| 2 | none | ptx | suite `passed: false` only because cuBLAS/cuFFT/cuRAND/cuBLASLt/cuSPARSE/cuSOLVER/NVRTC were not installed; the 29 checks that need only the driver passed |
| 3 | pip 12.9 | ptx | **passed, 37/37** |
| 4 (**stock 580.178.04**) | pip 12.9 | ptx | passed, 37/37 |
| 5 | pip 12.9 | cubin | **passed, 37/37** |
| 6, 7, 8 | Ubuntu 12.0.1 | cubin | failed: `FAIL cuCtxCreate(&ctx_b, 0, dev): status=1` |
| 9 | Ubuntu 12.0.1 | ptx | failed the same way |

- The kernel argument was either `target/hardware-hello/native_hello.sm70.cubin` or a `native_hello.ptx` with `.target sm_70`.
- Every run that reached the hardware:
  - unloaded cleanly;
  - took 7-11 s of guest time;
  - ended with `timed_out: false`, `host_oops_or_unknown_taint: false` and `inputs_changed_or_unknown: []`.

### Paired stock 580.178.04 baseline `[O]`
Run 4 (stock) repeats run 3 (nvdriver) with the same guest command, kernel file, CUDA libraries and userspace.

- **All digests are equal**, `cufft_digest` (`0xa040fd07`) and `cufft2d_digest` (`0x172a25d6`) included, and both runs pass 37/37.
- Of the suite's 81 top-level result fields, 79 are equal. The other two:

| Field | nvdriver | stock |
|---|---|---|
| `total_mem` | 8283160576 | 8163426304 |
| `attributes.pageable_memory_access` | 0 | 1 |

- `nvidia-smi` agrees with the first row: FB `Reserved` is 293 MiB under nvdriver and 407 MiB under stock. BAR1 `Used` is 0 MiB and 2 MiB.
- These are the two differences that [the GTX 1650 (TU117) report](FIELD-REPORT-gtx1650-tu117-vfio.md) lists as F-017 and F-016, here on TU106.
- `total_mem` was changed after these runs, by #1887 (`a50ad920`), which models stock's reserved heap on Turing: see the 2026-12-22 run below, which re-checks it on this card.
- One run of each driver. This is not a performance comparison.

### 2026-12-22 re-run: `total_mem` on 580.178.04 and 620.73.04, and #1577 with Ubuntu's libraries `[O]`
Same card and host, a later live USB session (kernel `6.8.0-41-generic` again). Six runs: three pairs of one nvdriver
run and one stock run, each pair with the same guest command and libraries. All six used the
`native_hello.sm70.cubin` kernel argument, unloaded cleanly and left the host taint unchanged.

| nvdriver build | Used for | `kernel-open/nvidia_rs.ko` sha256 |
|---|---|---|
| `master` `27e8a7b7` | 580.178.04, both pairs | `8f5971330c374fb56dd64672f663ec7e8f9f3c52a335573f447e81d4b535aca6` |
| `1e310887` (the open #1940 stack), `ga10x_gsp_rm=620.73.04` | 620.73.04 | `c4f2d9f78efa41fc09451c782f8a9d02953eec748a9982dc9ab0513ad244ba09` |

| Release, CUDA libraries | Suite, nvdriver / stock | `total_mem`, nvdriver | `total_mem`, stock |
|---|---|---|---|
| 580.178.04, pip 12.9 | 37/37, 37/37 | 8163164160 | 8163426304 |
| 620.73.04, pip 12.9 | 37/37, 37/37 | 8302886912 | 8178630656 |
| 580.178.04, Ubuntu 12.0.1 | 36/37, 36/37 | 8163164160 | 8163426304 |

In each pair the only differing result fields are `total_mem` and `pageable_memory_access` (0 under nvdriver, 1 under
stock); all digests are equal. `tools/probe_fb_stats.py` worked in the three stock runs and failed in the three
nvdriver runs (`no Device Minor ... in /proc/driver/nvidia/gpus`), so nvdriver's heap range below comes from its log.

**580.178.04: nvdriver is 262144 bytes (256 KiB) low, and the heap base accounts for all of it.**

| | Range | Source |
|---|---|---|
| nvdriver | `0x1fc0000`..`0x1f3d6ffff` | `static info: FB length, heap base, limit` log line, before the CPU-RM's reservations |
| stock | `0x1f80000`..`0x1e88bffff` | `fb_regions` of the probe, after them |

`turing_total_from_usable` (#1887) takes the CPU-RM's reserved memory (`0x30000`) and then the reserved heap off the
usable range. `[E]` Its inputs and results for the range up to nvdriver's limit `0x1f3d6ffff`:

| Heap base | Usable bytes | Model | Compared with |
|---|---|---|---|
| `0x1fc0000` (nvdriver's) | 8352628736 | 8163164160 | equals nvdriver's `total_mem` |
| `0x1f80000` (stock's) | 8352890880 | 8163426304 | equals stock's `total_mem` |

So the model is exact on this card, and nvdriver's heap starts 256 KiB too high. `[A]` That is the size of the VGA text
console reservation. The 580.178.04 `RmDeterminePrimaryDevice` (`osinit.c:968`) clears `primary_vga` for a
passed-through GPU, so stock reserves nothing here; nvdriver applied the reservation because this card is the guest's
boot VGA device.

**620.73.04: nvdriver is 124256256 bytes (118.5 MiB) high.** The stock region is `0x1fc0000`..`0x1e977ffff`;
nvdriver's heap is `0x1fe0000`..`0x1f4c3ffff`. The cause of the total was not investigated here. This is a data point
for #2272.

**Ubuntu's CUDA 12.0.1 libraries: #1577 did not reproduce.** No `RM_MAP_MEMORY status=0x1f` was logged and `ctx2_ok`
and `multi_ctx_ok` pass, where 4 of 4 runs of the first session failed. One run on the newer `master`; which change
fixed it was not determined. The single failing check, `primary_ctx_ok`, fails under both drivers. It
combines three conditions, and which of them fails was not determined for either driver.
`cufft_digest` is `0xf6a9a573` under both drivers with these libraries and `0xa040fd07` under both with the pip ones, so
on this card the value follows the libraries, not the driver.

### CUDA Parity Suite digests vs recorded runs `[O]`/`[A]`
The passing run's digests were compared with the GV100 runs recorded in `reports/final-parity-v19-3d-rust.json` and `reports/final-35c2-parity-v19-3d-rust.json`. Those runs match stock on GV100. On this card, **24 of 25** digests are identical, including:
- `fp64_3d`, `multistream`, `graph`, `coop`, `capture`, `vmm`, `async_pool`;
- the three cuBLAS digests, `cublaslt`, `curand`, `nvrtc`, `cusparse`, `cusolver`;
- `uvm_managed`, `global_sym`, `tex2d`, `surf3d`, `graph_mem`, `graph_child`, `multi_ctx` and the four `kernel_digests`.

The one that differs is `cufft_digest`: `0xa040fd07` here, against `0xf6a9a573` in the recorded runs. `cufft2d_digest` has no recorded value to compare with.

`[A]` cuFFT selects architecture-specific kernels, and the cuFFT versions differ (the version behind the recorded runs is not stated). So this may be a library or architecture difference rather than a driver one. On this card, changing the libraries alone gives the recorded value (2026-12-22 session), which points to the library version, but does not prove it for the GV100 runs.

`[O]` For the PTX kernel and the pip CUDA 12.9 libraries on this card, the driver is not the cause: stock 580.178.04 (run 4) gives the same `0xa040fd07` as nvdriver (run 3). The cubin run 5 gave that value too; it was not repeated under stock in that session, but the 2026-12-22 cubin runs with the same libraries give `0xa040fd07` under both drivers.

### What failed in the first session `[O]`
**A second CUDA context failed with Ubuntu's CUDA 12.0.1 libraries** (issue #1577):
- It did not reproduce in the one 2026-12-22 run on `27e8a7b7`.
- With the Ubuntu packages, the suite stopped at its second context every time: 4 of 4 runs, with either kernel argument.
- Each failing run logs the same two maps, at the same handles, just before the failure:
  ```
  nvidia_rs: rt RM_MAP_MEMORY handle=0x5c000014 status=0x1f
  nvidia_rs: rt RM_MAP_MEMORY handle=0x5c000126 status=0x1f
  ```
- No passing run logs any `status=0x1f`.

This is the failure #1577 describes for cards whose BAR1 is shorter than video memory: a CPU map outside the static 256 MiB 1:1 window fails with `0x1f`, and the next context does not come up.
- `[A]` The CUDA 12.0.1 libraries probably place a CPU-mapped allocation of the first context outside the window. On `0ec167a0` that happened every time on this card.
- The data was also posted on #1577.

### Minor findings (report only)
- `src/nvidia/kernel/ga10x_gsp.rs:1817` prints `gsp_ga10x.bin: .fwimage bytes, ...` for every chip on this path, including TU10x.
  - `[O]` On this card, only `gsp_tu10x.bin` was installed and the image loaded. The `.fwimage` length `0x1d0eea0` fits that 30,483,544-byte file.
  - The label is therefore fixed text, not the file name, and reads misleadingly on Turing.
- The GSP release line reads `ga10x: GSP-RM release (580.196.07 = 1, else 580.178.04) 0`. With only 580.178.04 firmware present it picked 580.178.04, as expected.

### Suggested support-matrix data (for the maintainers to decide)
- This is the first RTX 2060 SUPER (`10de:1f06`) data point. Earlier TU106 points are the RTX 2060 (#436) and RTX 2070 reports, both bare metal and on stacked branches.
- On bare `master` in a VFIO guest:
  - GSP-RM boot and unload are clean;
  - `nvidia-smi` works;
  - the CUDA Parity Suite passes 37/37 with current CUDA 12 libraries;
  - #1577 reproduced with the CUDA 12.0.1 libraries in the first session, and not in one run on `27e8a7b7`.

### 2026-12-29 addendum: stock `620.85.02` desktop idle on TU106 `[T]`

Bare-metal Gentoo 2.18, kernel `7.4.0-gentoo`, KDE Plasma Wayland on this card, sampled for 12 minutes after stopping background GPU clients (`llama`, `handy`, `thorium`), on stock NVIDIA `620.85.02` (GSP firmware `620.85.02`, persistence mode off). This is not an nvdriver run, and it is not headless idle: `kwin_wayland` is the only remaining GPU client and keeps the display active.

A 12-minute run from `2026-12-29 23:36:51` to `23:48:56` took 49 samples every 15 s with `nvidia-smi --query-gpu=...`:

| Metric | Min | Max | Mean | Median |
|---|---:|---:|---:|---:|
| SM clock, MHz | 375 | 540 | 433.16 | 435 |
| Graphics clock, MHz | 375 | 540 | 432.86 | 435 |
| Memory clock, MHz | 405 | 405 | 405 | 405 |
| Power, W | 19.85 | 20.90 | 20.17 | 20.15 |
| Temperature, °C | 38.97 | 43.75 | 40.37 | 39.91 |
| GPU utilization, % | 34 | 36 | 34.86 | 35 |
| Memory used, MiB | 311 | 325 | 313.49 | 312 |

- **P-state:** `P8` in 49/49 samples; `clocks_event_reasons` was `0x1` (Idle) in 49/49.
- **SM clock distribution:** 375 (1), 390 (4), 405 (8), 420 (10), 435 (8), 450 (9), 465 (6), 495 (2), 540 (1) MHz.
- **Last sample:** `23:48:56`, P8, 405/405 MHz, 19.85 W, 39.06 °C, 35 % utilization, 311 MiB.
- **An earlier run with background clients** (`llama`, `handy`, `thorium` active; 41 samples, 10 min) left P8: P8 29, P5 5, P2 7, up to 2025 MHz SM / 59.56 W. After those processes were stopped, the run above stayed in P8.
- **Compared with stock 580.196.07 headless** on TU102 (`FIELD-REPORT-rtx-2080ti-tu102-vfio-580-196.md`, P8 300/405 MHz, 0.64–1.40 W) and TU117 (`FIELD-REPORT-gtx1650-tu117-vfio.md`, P8 300/405 MHz, 7.6 W), the higher TU106 power and SM clocks here are consistent with the active desktop compositor (34–36 % utilization), not a P-state failure. It is not a same-card stock-580 or nvdriver comparison.
- The card was not tested headless, and stock `580.196.07` was not installed on this host. The 49-row CSV is kept by the reporter and can be attached on request.

### Limitations
- One card. The 2026-12-18 and 2026-12-22 sessions were a VFIO guest only: no bare-metal run, no display output test and no performance measurement on nvdriver or stock 580. The 2026-12-29 addendum is bare-metal desktop on this card, stock `620.85.02` only.
- The first session has a single stock run (580.178.04, PTX kernel, pip CUDA 12.9 libraries); its CUDA 12.0.1 failure was not repeated under stock then. The 2026-12-22 session adds three stock runs, all with the cubin: 580.178.04 with each library set, and 620.73.04 with the pip libraries.
- Each 2026-12-22 configuration was run once per driver.
- The guest used the host kernel and `/usr`. The host was a live image, so the setup cannot be reproduced bit for bit from a package list.

### Raw data
The `serial.log` and `report.json` of each run are kept by the reporter and can be attached on request. `log_sha256` of the passing run 5: `8a30669010ec381b51fa4505fea17243c89c21b03807c41a8f15c357c663a01e`.
