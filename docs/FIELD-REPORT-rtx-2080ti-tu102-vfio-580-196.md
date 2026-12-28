# Field report: GeForce RTX 2080 Ti (TU102, 22 GiB), VFIO guest, Ubuntu 26.04 kernel 7.0.0-48 (`580.196.07` GSP-RM)

Status: **observed on physical silicon, 2026-12-24.** First GeForce RTX 2080 Ti (`10de:1e07`) report. TU102 on the
`580.196.07` GSP-RM path was reported earlier in `#771` (see `docs/FIELD-REPORT-quadro-rtx6000-tu102-vfio.md`). The card carries
**22 GiB** of GDDR6 (aftermarket memory upgrade; stock 2080 Ti is 11 GiB). Stock `580.196.07` and nvdriver ran in the
same guest on the same card, one after the other, with the same userspace, firmware and test binary. `[O]` = observed
on this hardware with nvdriver, `[T]` = stock driver observed on the same hardware.

## Environment

- Host: Proxmox VE, card passed through with VFIO (all four functions: VGA `01:00.0`, audio `.1`, USB `.2`, UCSI `.3`).
  OVMF firmware; **Secure Boot disabled** in the guest for both arms.
- Guest: Ubuntu 26.04.1 LTS, kernel `7.0.0-48-generic`, 16 vCPU, 91 GiB RAM, Q35, booted to `multi-user.target`
  (no desktop). GCC 15.2 system compiler, glibc 2.43.
- GPU: GeForce RTX 2080 Ti Rev. A, TU102 `10de:1e07` rev a1, VBIOS `90.02.42.00.0C`, 22528 MiB FB, 256 MiB BAR1
  (Region 1, 64-bit prefetchable), PCIe Gen3 x16.
- Stock driver: `NVIDIA-Linux-x86_64-580.196.07.run`, sha256
  `0aab0518db53cf73c412dc7f32bbc850ca95e839d8923d0de4bff42c1c9169ce`, installed `--kernel-module-type=open`.
  Firmware `nvidia/580.196.07/gsp_tu10x.bin` sha256
  `92dcc3062da0f452cddbeba97cab1ab89f4b8aec90a5df704d5fdea73665aab9`.
- nvdriver: `master` `87f84091f755aaa7e9aca0cf2034f4b63466eba3`, Rust `1.100.0` (pinned), built and loaded by
  `./install.sh` with `MODPROBE_ARGS="pci_target=* runtime_engines=1 driver_version=580.196.07"` (the installer added
  `uvm_sysfs_compat=1`); default `ga10x_gsp=1`, `AUTOLOAD=0`. Stock modules stayed installed and were only unloaded.
  `nvidia_rs.ko` sha256 `1fc5d488bdf63dfbc49a10ca962bee382f976aac728fe3b5bc589ea07c78a37b`,
  `nvidia_rs_uvm_bridge.ko` `8809fcc5…`, `nvidia_rs_modeset_bridge.ko` `d876da04…`, `nvidia_rs_modeset.ko`
  `07c89cce…`, `nvidia_rs_drm.ko` `aa7cc3f2…`.
- Test binary: small CUDA smoke program built once with CUDA 12.8.1 `nvcc` (`-arch=sm_75`, host compiler `g++-14`)
  and run unchanged on both arms. CUDA runtime 12.8 on the 580 driver API (13.0). It checks a 16 Mi-element vector
  add on the host, and times pinned H2D/D2H (10 × 64 MiB), D2D copy (20 × 64 MiB) and an FP32 FMA loop.

## Bring-up `[O]`

First open with `driver_version=580.196.07` selects the 580.196.07 GSP-RM release (`GSP-RM release (580.196.07 = 1, …) 1`):

- `gsp_tu10x.bin: .fwimage bytes, pages, table pages, signature bytes 1d12ea0 1d13 f 1000`
- `fwsec-frts: result, error, WPR2 lo, hi 0 0 57fe000 57fee00`
- `booter-load (halted, mbox0, mbox1, falcon) 1 0 0 840000`
- `GSP-RM up: ms after booter-load, result 388 0 0 0`: GSP-RM up **904 ms** after booter-load (`0x388`), result 0.
- `static info: FB length … 580000000` (22 GiB), heap base `7900000`.
- BAR1 static and dynamic checks pass (`6a102b1a 51de0ba1`); dynamic BAR1 window active.

Modules loaded: `nvidia_rs`, `nvidia_rs_uvm_bridge`, `nvidia_rs_modeset_bridge`, `nvidia_rs_modeset`, `nvidia_rs_drm`.
No Xid, `BUG:`, `Oops`, `WARNING:`, call trace or hung task in `dmesg` for either arm.

## Results `[O]` `[T]`

Same test sequence on each arm: `nvidia-smi -L`, `nvidia-smi -q`, `nvidia-smi --query-gpu=…`, CUDA smoke.

| | Stock `580.196.07` `[T]` | nvdriver `87f84091` `[O]` |
|---|---|---|
| `nvidia-smi -L` / `-q` / `--query-gpu` | PASS / PASS / PASS | PASS / PASS / PASS |
| `-q`: `Invalid Argument` fields / `: N/A` lines | **0 / 78** | **0 / 78** |
| `-q`: Driver / CUDA / GSP Firmware | 580.196.07 / 13.0 / 580.196.07 | 580.196.07 / 13.0 / 580.196.07 |
| CUDA smoke | PASS | PASS |
| Vector add mismatches | 0 | 0 |
| H2D / D2H pinned | 11.96 / 13.13 GB/s | 12.17 / 13.13 GB/s |
| D2D copy | 485.05 GB/s | 482.72 GB/s |
| FP32 FMA | 15328.2 GFLOPS | 16600.5 GFLOPS |

Transfer and D2D results match within noise. **The FP32 gap is not a driver difference:** the kernel runs for a few
milliseconds, clocks were not locked, and an earlier stock run in the same guest measured 11800.3 GFLOPS. Treat
FP32 here as a sanity check only.

`nvidia-smi` under nvdriver logs these non-fatal `rt RM_CONTROL` statuses during `-L`/`-q`/`--query-gpu`; the
`-q` output is complete and has no `Invalid Argument`, so they look like optional-query responses, as in the Quadro
RTX 6000 report:

| Control | Status | Count |
|---|---|---:|
| `0x2080014b` | `0x57` `OBJECT_NOT_FOUND` | 5 |
| `0x20801322` | `0x56` `NOT_SUPPORTED` | 1 |
| `0x20801344` | `0x56` `NOT_SUPPORTED` | 1 |
| `0x20801357` | `0x56` `NOT_SUPPORTED` | 1 |
| `0x20809038` | `0x56` `NOT_SUPPORTED` | 1 |
| `0x90e70113` | `0x55` `NOT_READY` | 1 |

## Teardown and stock reload `[O]` `[T]`

nvdriver was removed with its `uninstall.sh`, then `rmmod` of the `nvidia_rs*` modules, about five minutes after the
test run:

- `nvidia_rs_modeset` frees all cursor/window/core objects (`rc=0x0`), client free `rc=0x0 tries=0`;
  `nvidia_rs_drm`, `nvidia_rs_modeset` and `nvidia_rs_modeset_bridge` log `unloaded`.
- `kernel-side video memory: peak, in use at teardown, reserved d10000 16b000 7000000 0`
- `fwsec-sb: result, status 0 0 0 0`
- `booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0` (WPR2 cleared)
- Stock `580.196.07` (`NVRM: loading … Open Kernel Module … 580.196.07`) loaded 4 s later; `nvidia-smi -L` lists the
  card. No Xid or Oops across the unload and reload.

## Idle power and clocks `[O]` `[T]`

**Right after load** (seconds after each driver was loaded, before any CUDA work), both arms report P0:

| | Stock `[T]` | nvdriver `[O]` |
|---|---:|---:|
| `-q` Instantaneous Power Draw | 43.88 W | 67.87 W |
| `--query-gpu` power.draw / clocks.sm | 28.40 W / 1350 MHz | 68.16 W / 1965 MHz |

**At steady idle** both drivers reach the same state. nvdriver was sampled after 12 to 15 minutes with no clients
(second load of the same build); stock was sampled after restore with persistence mode on (`nvidia-smi -pm 1`) and
well over 10 minutes idle. Eight `--query-gpu` samples 20 s apart on each arm:

| | Stock `580.196.07`, `-pm 1` `[T]` | nvdriver `[O]` |
|---|---|---|
| P-state / SM / memory clock | P8 / 300 / 405 MHz (8 of 8) | P8 / 300 / 405 MHz (8 of 8) |
| `Clocks Event Reasons: Idle` | Active | Active |
| power.draw | 0.64 to 1.40 W (`-q`: 2.58 W) | 0.64 to 1.05 W (`-q`: 1.00 W) |
| Temperature / fan | 23 °C / 40 to 41 % | 23 °C / 40 to 41 % |

**Idle behaviour matches stock.** The higher P0 reading right after load is transient on nvdriver. The P8
`power.draw` of about 1 W is low for this board, but stock reports the same, so it reflects how this card's power
telemetry reads at P8, not an nvdriver difference. With persistence mode off, stock instead re-initialises the GPU
on every `nvidia-smi` call and reads P0 / 1350 MHz / about 28 W, so idle comparisons need `-pm 1` on the stock arm.

## Rough edges

- **`install.sh` needs the stock kernel modules installed, not only stock userspace.** In an earlier attempt the
  stock driver was reinstalled with `--no-kernel-module` before running `install.sh`. The build then stops at
  `make uvm-bridge` with a Python traceback from `tools/check_uvm_symbol_conformance.py`
  (`modinfo -n nvidia-uvm` and `nvidia-current-uvm` both exit 1) instead of a message saying the stock
  `nvidia-uvm.ko` is required or that `NV_RS_STOCK_UVM_KO` can point at one. Leaving the stock driver installed and
  only unloaded fixed it.
- Build warnings with the pinned Rust `1.100.0` on this kernel: `unknown and unstable feature specified for
  -Ctarget-feature: harden-sls-ret` / `harden-sls-ijmp`, plus a few lint warnings. Not fatal.
- Not nvdriver issues, but they cost time on Ubuntu 26.04 and may help the next tester: CUDA 12.8's `cuda-installer`
  needs `libxml2.so.2` (26.04 ships only `.so.16`), CUDA 12.8 rejects GCC 15 (use `-ccbin g++-14`), and its
  `crt/math_functions.h` clashes with glibc 2.43's `noexcept` declarations of `rsqrt`/`sinpi`/`cospi` (+`f`). Driver
  580.196.07 itself installed cleanly. systemd 259 also emits OSC 3008 prompt markers that some SSH clients print raw.

## Limitations

- One run per arm with a short smoke test. No locked clocks, no repeats, no in-tree CUDA Parity Suite, no
  `cudaload`, no LLM/PyTorch workload.
- 580.178.04 GSP-RM, display, video engines, suspend/resume and P2P were not tested.
- Proxmox host version and IOMMU settings were not recorded.

Raw logs (both arms' `dmesg`, `nvidia-smi -q`, `lspci -vvv`, module lists, install logs) are in a results tarball,
available on request.
