# Field report: GeForce RTX 4090 (AD102), Void Linux, kernel 7.3.1: second round with 615.71.09

Status: **observed on physical silicon, 2026-12-27.** This is field evidence, not a parity claim. It follows the
[first report](FIELD-REPORT-rtx-4090-ad102-615.md) of 2026-12-09/10 on the same machine and closes three of its open
points: CUDA in the desktop configuration, a monitor that goes away and comes back, and a formal desktop run.

- **Compute:** the parity suite passes with the installed 615.71.09 userspace, and all 28 digests equal stock.
- **Desktop:** Stage 1 passes the 25 checks of the test suite: three monitors, OpenGL, Vulkan, video, DPMS, monitor
  power-off, CUDA beside the desktop, and the login screen.
- **Channel fault:** a CUDA process that writes to an illegal address, and the processes after it, make the same 1162
  ioctls as under stock, with the same order, return codes and RM statuses. The other reply bytes were not compared.
- **GSP-RM sleep:** GSP-RM saves itself, is unloaded and resumes with its objects (self-test, not a system suspend).
- **HMM:** GPU faults on `malloc()` memory, migration to video memory and back, prefetch and advise all pass with
  correct data. They are slower than stock (below).
- **GPU removal under a DRM client** (native Stage 2 modules): the client gets `SIGBUS` and `ENODEV`, the unbind does
  not wait for it, and the kernel log stays clean.

Tags: `[O]` observed on the card, `[A]` derived from source. Host identifiers are redacted.

## Environment

| Item | Value |
|---|---|
| GPU | 1× GeForce RTX 4090 (AD102, `10de:2684`), 24564 MiB, at `0000:0d:00.0`; the only GPU and the display GPU |
| Monitors | three DisplayPort monitors, 1920×1080 at 144 Hz each |
| OS / kernel | Void Linux (runit), bare metal, kernel `7.3.1_1`, `CONFIG_X86_KERNEL_IBT=y` |
| Installed NVIDIA stack | 615.71.09: userspace, Xorg DDX, stock `nvidia-modeset.ko` and `nvidia-drm.ko` |
| Boot path | GMCAPI path, GSP-RM 615.71.09 (`ga10x_gsp_rm=615.71.09`) |
| Stock reference | the stock 615.71.09 open modules on the same machine, 2026-12-26 and 27 |

## Tree under test

The integration branch `staging` of the fork `Lolzen/nvdriver`, commit `1a9a3a41`: `master` up to `dcbbc22d`, work that
is not proposed yet (HMM range policies, GSP-RM sleep on the GMCAPI path), and these open PRs:

| PR | Head in the tree |
|---|---|
| #2975 | `18fb3844` |
| #2978 | `78f041fd` |
| #3150 | `fca099b2` |
| #3151 | `985be474` |
| #3536 | `d6bd1d37` |
| #3537 | `e40a440f` |
| #3538 | `00e46ac7` |

A result here is therefore evidence for that tree, not for `master`.

The offline gate passed for this commit on the machine's kernel (5297 tests, 0 failed), with the QEMU guest tests, both
without and with an IOMMU. The desktop, the suite and sections 4 to 7 ran the same module (srcversion
`79AE251A9BE8C7D11269FC1`). The build says `-dirty` because the machine's own gate runs had rewritten files under
`reports/`; no source file differed.

## What worked `[O]`

### 1. Compute trial (`run-20261227-073013`)

`sudo GSP_RM=615.71.09 bash tools/ada_single_gpu_trial.sh run`, in the test boot the script's header describes.

- GSP-RM 615.71.09 booted (`GSP_INIT` `NV_STATUS 0`); `nvidia-smi -L` and `-q` worked.
- `cuda_basic`: the host-device round trip was correct.
- Parity suite: `passed`. Of its 109 result fields 108 equal stock, among them all 28 digests (cuBLAS, cuBLASLt, cuFFT,
  cuRAND, cuSPARSE, cuSOLVER, NVRTC, textures, graphs, managed memory). The other is `pageable_memory_access`, 0
  instead of 1: this load has HMM off, which is the module's default.
- Throughput, three runs each:

  | Measure | Stock | `nvidia_rs` |
  |---|---|---|
  | D2D copy | 784–854 GB/s | 919–920 GB/s |
  | Stream triad | 816–848 GB/s | 925 GB/s |
  | FP16 GEMM | 169.9–172.9 TFLOPS | 169.3–171.1 TFLOPS |
  | FP32 GEMM | 54.5–55.4 TFLOPS | 59.2–60.1 TFLOPS |
  | PCIe H2D / D2H | 23.4–23.5 / 23.9–24.0 GB/s | 23.6–23.8 / 24.7–24.8 GB/s |
  | Kernel launch | 4.2–4.7 µs | 4.0–4.1 µs |
  | Transformer step | 5.48–5.53 ms | 5.73–5.74 ms |

  The two columns are not a comparison of the drivers: stock ran beside the desktop, `nvidia_rs` in the test boot
  without one. The transformer step is the one measure on which `nvidia_rs` was slower (about 4 %).
- Health: taint unchanged (12288, also set by the stock driver), no Xid, no hung task.

The script reports `result=fail` for this run and the next. The only cause is the FB statistics probe (`rc 2`):
`NV2080_CTRL_CMD_FB_STATS_GET` (`0x2080132f`) is not answered. The probe's other two queries (region table, FB info)
succeeded.

### 2. GSP-RM sleep self-test (`run-20261227-074309`, `gsp_sleep_selftest=1`)

At the first open, GSP-RM was asked to save its state, unloaded and booted again from what it had saved:

```text
ga10x: sleep: GSP-RM unloaded (RPC result, suspended, halted, ms) 0 1 1 c8
ga10x: sleep: GSP-RM resumed (ms) 118 0 0 0
ga10x: sleep self-test: PASSED if 1, 0 (same static info, free of the object made before it) 1 0 0 0
ga10x: sleep copy self-test: PASSED if 0 (wrong words after, words wrong before, us to VRAM, us from VRAM) 0 2000000 28bd 2762
```

Values are hexadecimal: 200 ms to unload, 280 ms to resume. The CUDA steps after it passed, again with every digest
equal to stock. The GPU kept its power throughout, so this does not show a system suspend. The result that counts is
the second value: GSP-RM freed an object that was made before the save, so it had restored its objects. With 615 the
static info (the first value) comes from the driver's own copy both times.

In the separate copy self-test, `0` is the mismatch count after the round trip
through VRAM. `2000000` is the hexadecimal count before the copy: the
destination was deliberately filled with a different pattern, so those
mismatches are expected. This verifies the copy path on a free VRAM range;
it does not verify that application VRAM survives power loss or that a
desktop session survives a reset or driver swap ([#2273](https://github.com/nvdriver/nvdriver/issues/2273)).

### 3. Stage 1 desktop

`tools/reload_stage1.sh`, then an unattended test suite (3.5 minutes): 25 checks passed, none failed.

| Area | Result |
|---|---|
| Login screen (sddm) | drawn on 5760×1080, OpenGL on the card, no error in its logs |
| OpenGL / Vulkan | 4.6 / 1.4.351 on the card; the Vulkan device UUID equals NVML's; `vkcube` ran 10 s |
| Vsync | 143.9 FPS on monitors of 143.85 and 143.98 Hz |
| DPMS off/on, outputs off/on | three outputs back with the same layout, vsync as before |
| CUDA beside the desktop | 8 of 8 `cuda_basic` runs correct |
| Video | NVDEC/NVENC through ffmpeg |
| hwmon | temperature, power, clocks and P-state; no value for `in0_input`, `temp1_crit`, `temp1_max` |
| Kernel log | no error line, no Xid outside the fault test, no task in state D |

The same three manual cases then ran on both drivers:

| Case | Stock | `nvidia_rs` |
|---|---|---|
| `glxgears` with vsync | 143.9–144.1 FPS | 143.8–144.3 FPS |
| `vulkaninfo` summary, `xrandr` modes | reference | no difference in modes or features |
| DPMS off and on | picture back | picture back |
| One monitor switched off and on | `disconnected`, then back with its mode and position | the same |

### 4. Faults in a user's kernel

With `uvm_kchan=1 uvm_r620_faults=2` (faults are cancelled), a kernel that reads an illegal address ended with
`CUDA_ERROR_ILLEGAL_ADDRESS` (700) after 0.01 s, and a new process worked at once.

With `uvm_kchan=1 uvm_r620_faults=3 uvm_hmm_migration=1`, `tools/cuda_rc_recovery_parity.c` was recorded under both
drivers with `tools/ioctl_capture`:

| | Stock | `nvidia_rs` |
|---|---|---|
| ioctls | 1162 | 1162 |
| order, return codes, RM status of each control and allocation | reference | equal for all 1162 |
| digests before / after the fault | `0xd35fddc5` / `0xf770adc5` | the same |
| the faulting process afterwards | new context refused with 700 | the same |
| a new process | works | works |

```text
NVRM: Xid (PCI:0000:0d:00): 31, name=cuda-rc-recover, MMU Fault: ENGINE GRAPHICS GPC2 GPCCLIENT_T1_0 faulted @ 0xde_adbe0000. Fault is of type FAULT_PDE ACCESS_TYPE_VIRT_WRITE
```

### 5. HMM: GPU access to `malloc()` memory

Loaded with `uvm_kchan=1 uvm_r620_faults=3`, then again with `uvm_hmm_migration=1` added. The same test programs ran
under stock. Every checked value was right in all three columns:

| 16 MiB of `malloc()` memory | Stock | `nvidia_rs` | `nvidia_rs`, migration on |
|---|---|---|---|
| Pages after the GPU wrote them | 4096 in system memory | 4096 in system memory | 4096 in video memory |
| CPU faults while reading them back | 0 | 0 | 4098 |
| Pages after a prefetch to the GPU | 4096 in system memory | 4096 in system memory | 4096 in video memory |
| Pages after a prefetch to the CPU | 4096 in system memory | 4096 in system memory | 4096 in system memory |
| CPU and GPU writing in turn, 8 rounds | both kept | both kept | both kept |
| `munmap`, `madvise(DONTNEED)`, process exit with pages on the GPU | correct | correct | correct |
| GPU write to read-only memory | 700, data unchanged | 700, data unchanged | 700, data unchanged |

Stock does not migrate here because its `uvm_disable_sam_migration` is `Y` on this machine, so the default of
`nvidia_rs` matches it. Taint, WARN/BUG and hung tasks: nothing new. The only Xid lines are the expected ones of the
read-only test.

**Slower than stock:** the migration test took about 1.7 s under stock, 4.1 s under `nvidia_rs` and 8.8 s with
migration. The kernel log shows why: the median gap between two serviced fault batches is 2.0 ms, in both
configurations. The fault worker sleeps for a timer tick after each pass, even while faults are waiting `[A]`
(`nv_rs_uvm_fault_work_fn`). Stock services batches in a loop, started by the interrupt.

### 6. Advise and prefetch

`uvm_prefetch_advise_test`, a version extended with `--memory malloc` and `--mode advise-only`, recorded with
`tools/ioctl_capture` under both drivers (migration on under `nvidia_rs`):

| Memory, mode | ioctls, both drivers | Result line (attributes, digests, failed calls) |
|---|---|---|
| `malloc()`, advise and prefetch | 590 | identical |
| `malloc()`, advise only | 582 | identical |
| managed, advise and prefetch | 600 | identical |
| managed, advise only | 592 | identical |

On `malloc()` memory both drivers accept every advise call, and the attributes still read back as unset.

### 7. GPU removal while a DRM client is open

With the native `nvidia_rs_modeset.ko` and `nvidia_rs_drm.ko` instead of the stock ones. According to the kernel log the
three monitors came up on the native modules (link training done, 1920×1080, console on them). A client then held the
card node, a mapped dumb buffer and its exported dma-buf while the GPU was unbound from the driver:

- The unbind took 0.35 s and finished while the client was still open.
- Both mappings then gave `SIGBUS`; ioctls gave `ENODEV`; closing took 5 ms.
- GSP-RM stopped cleanly, both modules unloaded, and there was no WARN, BUG or Oops.

There is no stock run of this test.

## Differences from stock `[O]`

| What | Stock | `nvidia_rs` |
|---|---|---|
| `0x2080132f` `FB_STATS_GET` | answered | `0xffff` |
| `0x90e70113` `BBX_GET_LAST_FLUSH_TIME` (`nvidia-smi -q`) | `0x56` `NOT_SUPPORTED` | `0x55` `NOT_READY` |
| `nvidia-smi -q`, Addressing Mode | HMM | None (HMM off by default) |
| Gap between serviced HMM fault batches | driven by the interrupt | 2.0 ms (median) |

No workload failed because of them. Only the `FB_STATS_GET` probe itself reports a failure (`rc 2`, section 1).

## Not tested

- **DisplayPort cable unplugged**, a **desktop on the Stage 2 modules** and **system suspend**: not tried.

## Reproduction

`make modules modeset-bridge` with the installed 615.71.09 stack, then (`NV_RS_ALLOW_UNSIGNED=1`
because these modules are not signed):

```sh
# compute, in the test boot without a desktop; the run restarts the machine when it ends
sudo GSP_RM=615.71.09 bash tools/ada_single_gpu_trial.sh run

# the same with the sleep self-test: select the test boot again after that restart, then
sudo GSP_RM=615.71.09 EXTRA_INSMOD="gsp_sleep_selftest=1" bash tools/ada_single_gpu_trial.sh run

# Stage 1 desktop; it ends the running session, so start it from a console or detached from the desktop
sudo NV_RS_ALLOW_UNSIGNED=1 bash tools/reload_stage1.sh
# with HMM
sudo NV_RS_ALLOW_UNSIGNED=1 NV_RS_EXTRA_ARGS="uvm_kchan=1 uvm_r620_faults=3 uvm_hmm_migration=1" \
    bash tools/reload_stage1.sh

# one capture, under stock and under nvidia_rs
sh tools/ioctl_capture/capture_stock.sh run <name> -- <program> [arguments]
```

The programs of sections 5 to 7 (`hmm_check.py`, `hmm_migrate_check.py`, `hmm_prefetch_check.py`,
`drm_removal_check.py` in `wip/`, and the extended `tools/uvm_prefetch_advise_test.c`) are on the branch `wip-tools` of
the same fork.

## Verification and hygiene

- Every number comes from the logs, result files and ioctl captures of the runs. The captures were compared by script:
  the calls in order with their status for the channel fault, the number of calls and the result lines for advise.
- The kernel log of every run was searched for WARN, BUG, Oops, Xid and hung tasks.
- This file was scanned for user and host names, local paths, GPU UUIDs, serial numbers, MAC and network addresses:
  none. The raw logs and captures contain such identifiers and are not published.
