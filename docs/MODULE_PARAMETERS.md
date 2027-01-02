# Module parameters, telemetry and runtime tuning

The `nvidia_rs` module options and live tuning knobs. Moved from the README; the installer writes them to `/etc/modprobe.d/nvdriver.conf` ([INSTALL.md](INSTALL.md)).

## Install & module options
Run `./install.sh` to install with `runtime_engines=1`, `pci_target=*`, and `BIND_DEV_NODES=1`. It extracts pre-GSP firmware packs, copies GSP blobs, writes `/etc/modprobe.d/nvdriver.conf` and udev rules, handles Secure Boot MOK signing, and on Volta `GV100` / Tesla V100 installs pinned [`volta-forever`](https://github.com/nbald/volta-forever) for CUDA 13 compatibility (pass `SKIP_VOLTA_FOREVER=1` to skip). Any `MODPROBE_ARGS` you pass are saved to `/etc/modprobe.d/nvdriver.conf` so they persist across reboots. `./uninstall.sh` unloads the modules and removes the files the installer wrote (`REMOVE_FIRMWARE=1` also deletes `/lib/firmware/nvidia-rs`). If the stock `nvidia` module is loaded, the uninstaller leaves `nvidia-persistenced` running.

For a targeted Ada GPU using the native GSP path, the installer stages missing R580 boot firmware before unloading drivers. If the 580.178.04 open-kernel object is outside the distro source tree, set `GSP_RM_OBJECT=/path/to/kernel-open/nvidia/nv-kernel.o_binary`. Set `EXTRACT_FIRMWARE=0` to manage extracted firmware yourself.

Or set options directly in `/etc/modprobe.d/nvdriver.conf`:

```text
options nvidia_rs pci_target=* runtime_engines=1
```

> **UVM bridge PMA window (`uvm_pma_window`):** On GV100 and pre-GSP GPUs, the UVM bridge PMA window defaults to disabled (`uvm_pma_window=0`, fail-closed `(0, 0)`) so the RM user heap keeps all available VRAM and `nvidia_rs_uvm_bridge` receives no PMA frames. If you load `nvidia_rs_uvm_bridge` for UVM PMA allocations, pass `uvm_pma_window=1` (for example in `/etc/modprobe.d/nvdriver.conf` or `MODPROBE_ARGS`).

Key module parameters:
- `v100_hbm_ndiv=0` *(default = the card's surveyed clock, runtime-writable `0644`)*: GV100 / CMP 100-210 HBM2 clock divider. Automatic error back-off stops at the surveyed clock, capped at 1107 MHz for a PCI-identified Tesla V100S and 877.5 MHz otherwise. Opt in to `82` (`1107 MHz` V100S spec / +26.2%), `80` (`1080 MHz` / +23%), or `78` (`1053 MHz` / +20%). One V100-PCIe-32GB field report saw hangs or NaN results at 1107 and 1053 MHz while stock clocks ran clean; stability varies by card ([Issue #76](https://github.com/nvdriver/nvdriver/issues/76)).
- `v100_hbm_ndiv_map=""` *(optional, runtime-writable `0644`)*: Per-BDF GV100 HBM2 NDIV overrides (e.g. `v100_hbm_ndiv_map="0000:81:00.0=67,82:00.0=82"`), falling back to `v100_hbm_ndiv`.
- `gv100_cg=0` *(opt-in, read-only `0444`, in the same form as `gm107_cg`)*: On GV100 / CMP 100-210, `1` loads the stock 580.178.04 OBJBUS clock-gating tables for the bus unit during StateLoad: BLCG `_nv030976rm` (register `0x1c00`) and SLCG `_nv030977rm` (register `0x1c04`), region `0x1000`, in the original first-open order. `2` loads the OBJBIF BLCG tables the original first open writes before them: `_nv030976rm` regions `0x0` (register `0x884e8`) and `0x8b000` (register `0x8e000`); the SLCG register `0x884ec` is not loaded: on a GV100 the stock OBJBIF child callback for it (`_nv019295rm`, selected by `_nv005862rm`) only returns and writes nothing, and the trace shows the register read-only. Every original register value is recorded before it is written and restored on teardown, in reverse order and verified. The result is noted in `dmesg` and never fatal. A value no provider serves fails the open with `-EINVAL`. Default `0`: the tables are not loaded, and the bus unit comes up as it does today ([Issue #1803](https://github.com/nvdriver/nvdriver/issues/1803)).
- `p100_hbm_ndiv=0` / `ga100_hbm_ndiv=0` *(opt-in, runtime-writable `0644`; plus `p100_hbm_ndiv_map` / `ga100_hbm_ndiv_map`)*: Multi-gen HBM2/HBM2e clock dividers for GP100 and GA100 (see `tools/hbm_gate.py`).
- `p4_gpc_ndiv=0` *(opt-in, runtime-writable `0644`)*: Tesla P4 (GP104 `10de:1bb3`) core clock in open loop at the boot voltage (stock divergence SD-5499 in [STOCK_DIVERGENCES.md](STOCK_DIVERGENCES.md)). `0` leaves the VBIOS clocks (NDIV 36, 455.6 MHz; NDIV 35 on a board whose VBIOS boots there). A nonzero value starts the controller at each runtime start (load, resume, or rebind); the GPC NAFLL then runs at that NDIV under load (405/32 MHz per step, at most `88` = 1113.75 MHz), with XBAR and SYS at 97 and 90 %. `88` is only the highest value the driver accepts, not a setting shown to be stable: the highest multiplier that computes correctly at the boot voltage has not been found on hardware yet (SD-5499), so a value that is too high can give wrong results. Raise it a few steps at a time and run a known-answer check (for example the CUDA parity suite) at each one. It never changes the voltage, and it puts the VBIOS clocks back at 80 °C (until 70 °C), without a temperature, after `idle_pstate_delay_s` without load when `idle_pstate=1`, when a rail PWM word changes, on any request word it did not write, and at unload. While the controller runs, every write takes effect at the next 200 ms tick: `0`, or any value up to the VBIOS's boot NDIV (`35` or `36`), lowers the clocks to the VBIOS clock and keeps the controller running, so a later nonzero write raises them again. When no controller started (the parameter was `0` at the runtime start, or the start was refused with a `not started` line) or it stopped on an error, a write takes effect only at the next runtime start. A restore that could not finish at a runtime stop is finished at the next runtime start, whatever the parameter is then. `dmesg` shows `p4_gpc_ndiv:` lines with the clock, the temperature and the rail words; the kHz values there are computed from the request words, not measured.
- `gp104_mclk_p0=0` *(opt-in, read-only `0444`)*: Tesla P4 (`10de:1bb3`) GDDR5 memory clock. `1` reads, at the start of the runtime and again at teardown, the memory clock route and PLL words (`0x101000`, `0x1373f4`, `0x137320`, `0x132000`-`0x132034`, `0x1373f0`, `0x137390`), the FBPA training status (`0x900974 + fbp*0x4000`) and `0x50` rank of the four FBPs and `0x88a20`, decodes the VBIOS Memory Clock Table, and logs the P0-switch verdict as `bringup note 4c470460` (bits `31:28`: `0` already at stock P0, `1` not a Tesla P4, `2` clock not decodable, `3` training not clean, `4` unexpected rank, `5` rank does not match the clock, `6` substate busy, `7` VBIOS table not read, `8` no table row for 3003 MHz, `9` all preconditions hold and no traced P4 switch script exists; bits `15:0`: MHz), the raw words as `4c470470`..`4c470485`, the 3003 MHz table row as `4c470462` and the teardown comparison as `4c470461` (`0` unchanged). It writes no register and never switches the clock: the card stays at the clock it started with (stock divergence SD-5489). Other GP104 boards get one identity read (`0x88000`) and nothing else; other values do nothing (`4c470463` notes an unknown value). Default `0`: nothing is read.
- `gddr5x_timing_profile=0` *(opt-in, writable `0644`; plus per-BDF `gddr5x_timing_map`)*: GDDR5X memory timing profile for Pascal GP102/GP104. The driver reads both values during adapter bring-up; a sysfs write does not retune a running GPU.
- `v100_p0_gpc_ndiv=511` *(default, runtime-writable `0644`, auto from VBIOS VPSTATE, capped at `172` / `1290 MHz` while NAFLL runs rigid open-loop `SW_OVERRIDE_NDIV`)*: GV100 dynamic P0 GPC NAFLL divider; writable live via `/sys/module/nvidia_rs/parameters/v100_p0_gpc_ndiv` (plus `v100_p0_gpc_ndiv_map` for per-BDF overrides, or automatic per-card calibration via [`nvdriver-tune`](AUTO_TUNE.md)). Explicit overrides such as `190` (`1425 MHz`) or `204` (`1530 MHz`) use PMU VOLT V/F scaling when `v100_pmu_volt=1`. Above `172` the rail is also not below the V/F curve of the card plus 43.75 mV, if the PMU gave the speed fuse of the die, and the clock is lower where the rail does not carry that (SD-5031 in [STOCK_DIVERGENCES.md](STOCK_DIVERGENCES.md)). Without that curve, and without `v100_p0_volt_uv`, a request above `172` is not above the VBIOS boost clock of the card: on a Tesla V100 PCIe (`1380 MHz`) `190` and `204` run at most at `184`, also under a lock floor, and `dmesg` says so in a `GV100 GPC voltage` line; on a board with an INA3221, `v100_pmu_power=1` lets the PMU give the fuse (SD-5479). The parameter always reads back the requested value; when the rail limits a request, `dmesg` shows a `GV100 P0 GPC NDIV request capped` line with the requested and applied NDIV/MHz once per distinct capped request on each GPU (an uncapped request in between re-arms it) ([Issue #367](https://github.com/QuixiAI/nvdriver/issues/367)).
  Values above `172` are not stable on every board: on three V100-SXM2 cards (16 and 32 GB), dense LLM prefill faulted
  at `1425 MHz` and was clean at `1290 MHz`, and on one of them raising `v100_p0_volt_uv` to 900 mV did not help
  ([#1740](https://github.com/nvdriver/nvdriver/issues/1740)). A passing `nvdriver-tune` GPC probe does not show that a higher clock is stable.
  With `0` at load the driver asks for no boost and leaves the GPC clock as it finds it: for example 555 MHz after a
  cold start, or a raised clock that an earlier stop of the driver could not lower again. Values from `205` to `510`
  and above `511` count as `0`, also in the map. Once the driver has raised
  the clock, a live `0` requests 555 MHz, or the lower end of a clock lock (`nvidia-smi -lgc`) above that. The power,
  voltage and thermal limits still apply to that request. An idle GPU follows after it wakes.
- `v100_pmu_volt=1` *(default)* / `v100_p0_volt_uv=0` *(default)*: Enables automatic PMU VOLT dynamic V/F scaling from VBIOS tables (`0` disables automatic V/F selection, keeping the boot rail and `1290 MHz` cap unless an explicit `v100_p0_volt_uv` target is set). A target outside `[800_000, 1_050_000] µV` is clamped to that range, and the maximum in the card's VBIOS limits it too. A target that is not a multiple of `6_250 µV` is rounded up to the next one, which is the voltage the card applies for it.
- `v100_pmu_power=0` *(opt-in, read-only `0444`)*: On a GV100, uploads the PMU's power tables from the card's VBIOS even if the driver finds an INA3221 power sensor on the board. Without that sensor it does so by itself, because it then reads the board power through the PMU.
- `v100_power_balance=0` *(opt-in, read-only `0444`)*: Groundwork for balancing the power inputs of a GV100. After the PMU's power tables (see `v100_pmu_power`), the driver also sends the voltage groups, unless this start already tried to load them to raise the voltage, and then clock groups 1 to 5. Without those power tables this parameter does nothing, so a board on which the driver finds an INA3221 power sensor also needs `v100_pmu_power=1`. Nothing is balanced yet (SD-189, SD-219).
- `idle_pcie_gen=0` *(opt-in, runtime-writable `0644`)*: On a GV100, lowers the PCIe link to Gen1 while `idle_pstate` holds the GPU idle, and restores the earlier speed on wake. Ignored for a card whose speed is set by `force_pcie_gen` or its map.
- `v100_cilp=0` *(default, read-only `0444`, requires module reload)*: On GV100, enables the opt-in `0x20801210` compute preemption mode request to be stored per channel group and written to its GR MAIN image. A live group is stopped through the `0xa06c` preemption path before the image write. `0` keeps the existing range-check-only reply and performs no context-image register or memory access.
- `nvlink=1` *(default, read-only `0444`)*: Brings up NVLink 2.0 when a GV100 with NVLink starts. `0` skips it.
- `v100_fan_control=1` *(default, read-only `0444`, requires module reload)*: On a GV100 with a fan, the PMU drives the fan by the card's own VBIOS curve while the driver runs. If the PMU refuses or does not answer, the first open fails (SD-185), and the kernel log names the step (`GV100 fan ... so the open fails`). `0` sends no fan command: the fan then keeps the speed it had at the first open, whatever the temperature, until the runtime ends and the card's own firmware gets it back. Use it only to find a fault. Cards without a fan ignore it.
- `unlock_nvenc_sessions=1` *(default)*: Removes the artificial 8-session concurrent NVENC limit on Pre-GSP and GSP-RM GPUs (`0x20808163`).
- `disable_cuda_p2=0` *(opt-in)*: Ignores CUDA Force-P2 memory downclocking (`0x00801909`) on GSP-RM GPUs to keep full factory P0 memory clocks during CUDA compute.
- `gpc_clk_offset_mhz=0` / `mem_clk_offset_mhz=0` *(opt-in)*: GSP-RM core and effective memory VF offsets in MHz, clamped to VBIOS safety bounds.
- `dmabuf_p2p_dynamic=0` *(opt-in, needs a build with `NV_RS_GPL_DMABUF`)*: Enables dynamic `move_notify` `dma-buf` P2P importers. The default build has no such parameter, and its dma-buf exports return `-EOPNOTSUPP`.
- `NVreg_GrdmaPciTopoCheckOverride=0` *(default, needs a build with `NV_RS_GPL_DMABUF`)*: In the default build this parameter does not exist and the dma-buf path it controls is stubbed out. Warns in the kernel log when a device (NVMe drive, network card, other GPU) imports video memory as a `dma-buf` over a PCIe path that the kernel does not list as safe for peer-to-peer DMA. Many such paths work, Intel desktops for example; if data is wrong or missing, the path is the likely cause. There is no warning in x86 virtual machines or on kernels without `CONFIG_PCI_P2PDMA`. `1` allows silently, `2` refuses all importers.
- `pascal_cold_post_unverified=0` *(opt-in, read-only `0400`, module-wide)*: Permit VBIOS cold POST on unverified GP102 (such as P102-100 `10de:1b07`), GP104 (except GTX 1080), GP106, GP107, and GP108 boards beyond the verified GTX 1080 Ti (`10de:1b06`), Tesla P40 (`10de:1b38`), GTX 1070, Tesla P4, and Quadro P400. For an unverified board in a fresh or idle state, cold POST starts only when its POST marker is readable and clear; a posted or unreadable marker returns to the ordinary geometry probe. A board this driver already launched Devinit on continues through its retry and recovery states. GTX 1080 remains refused, and chip selection still uses live `PMC_BOOT_0`. If a kernel log reports `Devinit DMA retained`, unbind the PCI function named by that line's device prefix. Unbind alone may not drain DMA; before unloading or reloading the module, wait for that function's existing `Devinit DMA cleanup complete; BAR0 released` line. The line means the retained PCI owner was released after DMA quiescence or physical disconnect.
- `gp100_cold_post=0` *(opt-in, read-only `0400`, module-wide, needs `runtime_engines=1`)*: Start a Tesla P100 PCIe 16 GB (`10de:15f8`) that the system firmware did not initialize, from its own VBIOS, at its first open. A card that is already initialized is only read. A cold card must be in its exact power-on state; any other state, board or VBIOS layout is refused with `-ENODEV`, and the kernel log says so. One attempt per card and module load, and one more after a system sleep if the last one succeeded. See [Starting a Tesla P100 that no firmware initialized](INSTALL.md#starting-a-tesla-p100-that-no-firmware-initialized) for the log notes and for what to do after a failure.
- `gp100_cold_fb=7` *(default, read-only `0400`, module-wide)*: Only on a P100 that `gp100_cold_post=1` started in this module load: set the memory-controller words that NVIDIA's driver sets at every start. Bit mask of three groups (`1`, `2`, `4`); `0` writes nothing, `128` only logs the words. A word with an unexpected value stops it before the first write, and the start goes on without it. On two cards, memory bandwidth was 477 GB/s without group `2` and 537 GB/s with it.
- `gp100_signed_gr=0` *(opt-in, read-only `0400`, module-wide, needs `runtime_engines=1`)*: Look for the signed graphics firmware of driver 580.178.04 when a Tesla P100 PCIe 16 GB (`10de:15f8`) opens, and check it: `gp100.fw`, and `bl.bin` and `ucode_unload.bin` of linux-firmware's `nvidia/gp100/acr` ([INSTALL.md](INSTALL.md)). A file that is missing or not usable, or a record of `gp100.fw` that does not match its SHA-256, fails the open before the card is set up, and the kernel log names the file. This version does not start FECS and GPCCS yet. Other boards start as with `0`.
- `ri_inforom=1` *(default; set `0` to disable, read-only `0444`, requires module reload)*: On Maxwell and Pascal boards other than the P100 PCIe 16 GB (`10de:15f8`), mounts the InfoROM that the VBIOS `RI` record locates for the OEM board info, image version and object version controls. Static stock disassembly [D]: `_nv005958rm` assigns OBJDCB slot `+0x100` to `_nv021800rm` before chip-tag branches; `_nv021800rm` reads the legacy DCB pointer at image `+0x36`; `_nv000063rm` reads the byte at that DCB header offset, `_nv000055rm` stores it, and `_nv000059rm` compares it with `0x3f` before the InfoROM SPI setup path. The mount applies that version threshold. The Pascal image corpus has 347/354 DCB versions at 0x41 and 7/354 at 0x40 [I/corpus], based on vbios-lab's DCB decoder at image `+0x36`; this is corpus context, not stock execution evidence. The low-offset floor and bounded-read refusals are nvdriver fail-closed choices; stock behavior for absent, malformed, or truncated DCB data is not established. When `NV_PMC_BOOT_0` differs from the value read at PCI probe, the mount also refuses (stock's lost-GPU signal); it refuses a `NV_PMC_BOOT_1` PRI fault (stricter than stock), and it refuses when bits 17:16 of `NV_PMC_BOOT_1` are 1, where stock reads a VF register that this driver does not model (stock may mount there). The area must also be 128-byte aligned, 256 bytes to 64 KiB long and inside the 1 MiB PROM window, the existing reader's bounds. A successfully mounted filesystem is reused across runtime reactivation, matching stock's retained `OBJINFOROM` mount across ordinary unload/load; failed first mounts remain unpublished and can be retried on a later activation. GPU removal unpublishes the facts of the GPU ID. After the runtime worker has stopped, it releases the slot that the removed PCI function owns. The GPU ID does not contain the PCI function: if two functions with one ID are bound, the removal of one also removes the facts of the other, and the slot of the other stays claimed until that function is removed. P100 uses the same slot lifetime while retaining its existing magic scan. SPI flag/device construction failures remain unmodelled.
- `unlock_ada_tensor=0` *(alias `unlock_tensor_fp32_acc=0`, opt-in)*: Multi-gen SM Speed-Select FP32-accumulate Tensor Core unlock (PLM-guarded).
- `unlock_ada_tpc=0` *(opt-in, read-only `0444`, experimental, requires `ga10x_gsp=1`; plus `ada_tpc_drop_ms=335`, where `0` selects the default `335` ms, `1..49` clamp to `50` ms, and values above `1000` clamp to `1000` ms)*: Ada Lovelace (`AD102`–`AD107`) pre-GSP `RECONF`-cut TPC reactivation via a 3-phase `GPC_OVR` (`0x820a40+4g`) handoff across GSP-RM boot on the `ga10x_gsp=1` path (Phase 1 arm before booter load, Phase 2 drop to stock `ada_tpc_drop_ms` ms after the `WPR_ALLOW_READ`/`WPR_ALLOW_WRITE` `T_gsp` anchor so signed SEC2 `AHESASC` sees stock fuses, Phase 3 restore 1 ms after WPR1 lock bit `0x80`; `ga10x_gsp=0` does not run the probe or handoff). Clean-room PLM-guarded: never ships or runs HS-Falcon/UEFI exploits and performs zero writes unless `RECONFIG_PLM` (`0x8200d8`) already allows CPU Level-0 writes (e.g., via an external pre-boot UEFI tool). Strictly excludes `OPT_TPC_GPCn_DEFECTIVE`, `OPT_TPC_GPCn_DISABLE_CP`, `OPT_TPC_GPCn_DISABLE`, `CTRL_OPT_TPC_GPC`, whole-GPC disables, and out-of-width/unreadable slots; never touches L2 cache or fused-off GPCs. On any boot-time readback mismatch, timeout, or bus error, the driver performs a readback-verified attempt to restore stock `GPC_OVR` and retains any unverified targets for one retry after GSP and SEC2 falcons halt on unload; unload performs a single readback-verified restoration attempt before teardown drops the handoff state, so if that unload attempt fails, `GPC_OVR` can remain unverified or modified until a cold power cycle. Volatile across cold power cycles and D3cold/RTD3; absence of defect flags does not guarantee stability. With `unlock_ada_tpc=0` (and `ga10x_gsp=1`), only a zero-write read-only diagnostic probe runs on Ada GPUs.
- `dyn_bar1_p2p=1` *(default)*: Enables Dynamic BAR1 P2P (`RMDynBar1P2PEnable=1` + `RMDisableFeatureDisablement=1` + `RMForceP2PType=2`) in the GSP-RM registry alongside `EnableResizableBar=1`. `RMForceP2PType=2` is NVIDIA's `NVLINK` P2P type (`nvrm_registry.h`: 1 PCIe, 2 NVLink, 3 C2C), not a BAR1 setting; stock reads that key in its CPU-side RM only, so what GSP-RM does with it is not known.
- `unpriv_profiling=1` *(default)*: Allows non-root CUPTI / `ncu` / `nsys` hardware performance counters (`RMRestrictProfilingToAdminUsers=0`).
- `disable_ecc=0` *(opt-in)*: Zero-reboot ECC disable toggle across RMAPI, UVM, and GSP-RM without flashing InfoROM. On a GV100 it changes only what NVML, other RM clients and UVM are told: the card keeps its ECC mode. After a system or runtime resume, or a PCIe error, only UVM is still told that ECC is off (SD-113).
- `live_pci_irq=1` *(default)*: Enables storm-guarded hardware MSI-X/PCI IRQ handling across PFIFO, PGRAPH, PMU, THERM, and HUB/MMU (`0` to disable).
- `sleep_save_vram=0` *(default)*: Experimental, GB20x with the 580 GSP-RM and AD10x with the 615 one. With `1`, a suspend saves the video memory and the GSP-RM state of a GPU that a CUDA program uses to system memory, so the program survives the sleep. With `2` it does so whatever uses the GPU, for a desktop session that should survive the sleep. It needs free system memory for the video memory that the programs use, for 256 MiB that they may still allocate, and for the driver's own part of the video memory. A sleep before which they allocate more is refused with `EBUSY`; the next one has room for it. One GPU is saved in a sleep: the first with a CUDA program that gets this memory, and only without one another GPU. The bare name and the letters of a bool still work: `Y` and `on` are `1`, `N` and `off` are `0`. Another number, also `02`, is refused: the module does not load with it, and a write at run time changes nothing. In suspend-to-idle `s2idle_keep_gpu` comes first when both apply. Hibernation keeps no GPU powered, so there this parameter alone decides: the image grows by as much and holds the programs' video memory, with `2` also that of a desktop session without a CUDA program. Use encrypted swap if others can read the disk, or set this to `0` before a hibernation to keep the video memory out of the image. Writable at run time.
- `s2idle_keep_gpu=0` *(default)*: With `1`, a GPU that a CUDA program uses stays powered during suspend-to-idle on AC power, so the program survives the sleep. Only for GPUs that run GSP-RM (Turing to Blackwell). The GPU draws its idle power meanwhile, also from the battery if the system is unplugged during the sleep; the clock boosts of the programs are taken back until the resume. Without a CUDA program, on battery, in S3 and in hibernation it is powered down as usual. With `2`, an initialised GPU stays powered whatever uses it and whatever the power source, for a desktop session that should survive the sleep, and S3, which would end that session, is refused with `EBUSY`, also with `sleep_save_vram`; hibernation still ends it, unless `sleep_save_vram` saves it. The system then has to use suspend-to-idle (`SuspendState=freeze` in systemd's `sleep.conf`). Writable at run time.
- `enable_resizable_bar=1` *(default)*: Expands BAR1 to the largest supported ReBAR aperture automatically.
- `force_p2p=0x11` *(default)*: Enables PCIe P2P Read+Write on eligible paths (`0x211` adds PCIe P2P Atomics, and `0` disables PCIe P2P). The Intel root-port guard applies at every setting.
- `v100_bar1_p2p=0` *(default = stock, read-only `0444`, requires module reload)*: GV100 PCIe peer-to-peer route. `0`: peer video memory of a GV100 pair is mapped with the peer aperture and reaches the other card through the P2P mailbox, as on stock. `1` (opt-in, stock divergence SD-5488): for a PCIe pair of two GV100s that `force_p2p` allows and that has no NVLink, the integrated UVM maps peer video memory as system-memory PTEs to the owner's BAR1 identity window, so copies and loads are plain PCIe writes and reads to the peer's BAR1; memory outside the window keeps the mailbox. Not used by the UVM bridge (`nvidia_rs_uvm_bridge`). The kernel log says `v100_bar1_p2p=1` when it is on. It changes no register, so unloading restores nothing.
- `force_pcie_gen=0` *(default, runtime-writable `0644`; plus `force_pcie_gen_map`)*: PCIe link-speed policy (`0` = automatic stock `580.178.04` Maxwell/Pascal XP BIF link training up to `min(hw_cap, upstream_max)`, untouched on other families; `1` or per-BDF `=0`/`=1` = explicit opt-out/untouched; `2`/`3`/`4` = explicit target generation override clamped to upstream bridge `LNKCAP`). On Pascal, a config-mirror retrain that leaves the link below its target retries the link-change command through the bounded PEX training sequence to reach the requested or automatically resolved speed.
- `vram_limit_mb=0` *(opt-in)*: Caps exposed VRAM size in MiB (useful for testing or isolating bad memory regions).
- `v100_internal_vram_mb=0` *(default, read-only `0444`, requires module reload)*: GV100/V100 top-of-VRAM region kept for the driver's own page tables, instance blocks, runlists, and GR contexts, in MiB (`0` = automatic stock-aligned FB-scaled reserve `212 MiB + ceil(FB / 512)` rounded up to an even MiB: `276 MiB` on 32 GiB and `244 MiB` on 16 GiB; explicit non-zero values are clamped to `192..1024` and rounded up to an even MiB, e.g. `512` restores the historical 512 MiB layout while `192` trims the reserve to the floor, returning +84 MiB on 32 GiB vs automatic `276 MiB`; ignored when `vram_limit_mb` clamps below 1 GiB). Bring-up notes `0x4957_0001` / `0x4957_0002` log the allocator window size excluding the 48 MiB top guard (`effective_reserve - 48 MiB`, e.g. `228 MiB` at default `276 MiB` on 32 GiB, `196 MiB` at default `244 MiB` on 16 GiB, `464 MiB` at explicit `512`) and bump-cursor usage in KiB at activate/deactivate.
- `rtd3_idle=1` *(default `0`, experimental; needs `rtd3_enable=1` and a build with `-DNV_RS_GPL_PM_RUNTIME=1`)*: Powers an unused laptop GPU off while programs still have it open, and brings it back when one uses it (GB20x with 580, AD10x with 615). `rtd3_idle_check_ms=5000` and `rtd3_idle_vram_mb=1024` *(both `0644`)* set how often it looks (at least 1000 ms apart) and up to how much used video memory it sleeps (0: never). `/proc/driver/nvidia/gpus/*/power` says what kept the GPU awake. See SD-83 in [STOCK_DIVERGENCES.md](STOCK_DIVERGENCES.md).
- `idle_pstate=1` *(default, runtime-writable `0644`; plus `idle_pstate_delay_s=5`, `idle_pstate_gpc_khz=0`)*: Built-in headless idle P-state governor (steps GPC & LOGIC rail to P8 `300 MHz / 650 mV` after `idle_pstate_delay_s` and wakes immediately on activity).
- `hwmon_poll_ms` *(hwmon-enabled builds only, default `500`, runtime-writable `0644`)* sets the minimum interval in ms between on-demand
  `hwmon` polls. `0` disables active polls and the RUSD observer. While the RUSD provider is live, the observer polls
  at intervals of at most 500 ms and stops at the first tick five seconds or more after the last refresh-capable
  sysfs read. A read resumes observation when the provider is available. If a sample's age cannot be established
  after a gap, the read can return `ENODATA` until a fresh measurement arrives. GSP-RM collection into the buffer
  continues independently of host polling. On Quadro GV100 and Tesla V100 PCIe 16 GiB, `temp1_input` (die),
  `temp3_input` (HBM2) and `power1_input` through `power3_input` read only the runtime worker cache.
  Samples expire 2,000 ms after acquisition regardless of this setting. A read never starts the worker or requests a sample.
- `gsp_abi=620` *(default)*: Selects R620 MCTP+NVDM framing (`580` for `580.178.04` compat). In auto mode the separate GSP path reports `620.85.02` to userspace and probes compatible `620.70.06`, `620.73.04`, or `620.85.02` firmware in that order; the default GA10x path uses R580 firmware. See [GSP firmware](GSP_FIRMWARE.md).
- With `driver_version=auto` and `strict_version_check=0` *(defaults)*, each open file keeps the version it negotiates. Files that skip negotiation use a shared fallback that tracks the most recently negotiated version.
  On hosts with mixed userspace versions, running a 620-series `nvidia-smi` can therefore change the version seen by a later 580-series CUDA process and cause `cuInit` to fail with error 803 ([#1581](https://github.com/nvdriver/nvdriver/issues/1581)).
  Set `driver_version=<ver>` to pin the fallback. The separate `strict_version_check=1` option restores strict stock version matching.
- `ga10x_gsp=1` *(default)*: Boots Turing through Blackwell (`TU10x`/`TU11x`, `GA100`/`GA10x`, `AD10x`, `GH100`, `GB10x`/`GB20x`) on GSP-RM `580.178.04` through `ga10x_gsp.rs` regardless of `gsp_abi`; with `driver_version=580.196.07`, TU102/TU116 and GA102-class GPUs boot GSP-RM `580.196.07` instead. Set `0` to use `gsp_bringup`.
- `ga10x_nvlink=off` *(default, read-only `0444`)*: With `probe`, a GPU on the GA10x path asks GSP-RM, once it is up, what it knows about NVLink, with the read-only queries NVIDIA's driver sends GSP-RM (`0x20800a87` device info, `0x20800a8e` IOCTRL info, `0x20800a90` links trained, `0x20800a93` link state and clocks), and logs each answer as kernel log lines starting `ga10x: nvlink probe:`: the discovered links and NVLink version, each link's IOCTRL, PLL partner and DL/PL version, which links are trained, and each link's state (3 = active, 2 = safe), sublink states, whether it is connected to a peer or to system memory, and its line rate. Nothing is trained, set or kept. The probe is the last request of the boot: it is skipped if GSP-RM has already left a request unanswered during the boot, and stops at its first transport error, so an unanswered probe request leaves no later boot request to reach the unanswered-request limit. The layouts follow the GSP-RM release booted (580, or the 620 profiles); a release without a verified layout (615.71.09) sends nothing. With `status` (GA102 to GA107 only), the GPU asks GSP-RM only the two discovery queries (`0x20800a87`, then `0x20800a8e` for each IOCTRL) once it is up and keeps what they report, as NVIDIA's driver does when it loads; userspace's `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS` (`0x20803001`) is then answered by nvidia_rs without GSP-RM, and `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS` (`0x20803002`) after one `0x20800a93` for the enabled links, so `nvidia-smi nvlink` sees the links the way it does under NVIDIA's driver (on a GA102 without a bridge: four links, all inactive) instead of "Device does not have or support Nvlink". A failed discovery leaves NVLink absent and both controls go to GSP-RM as with `off`. Nothing is trained, enabled or synced. Use it as `options nvidia_rs ga10x_nvlink=status`. Any value other than `off`, `probe` or `status` is logged and sends nothing. Stock divergence SD-300 (`probe`), SD-301 (`status`).
- `ga10x_events=1` *(default)*: Delivers RM events from GR and copy-engine non-stall interrupts on GA10x and GV100 so blocking-sync waits wake right away instead of hitting `libcuda`'s 100 ms fallback timer.
- `gsp_bar2_window=0` *(opt-in, read-only `0444`, Turing on GSP-RM only)*: Sets up a 16 MiB BAR2 window onto the driver's own video memory at boot, checks it and logs the result (`BAR2 window: ...`). `0`: off, BAR2 is not touched. `1`: set up and checked only. `2`: also times page table writes through BAR1, PRAMIN and BAR2 at boot and logs the times. `3`: the driver writes the GPU's page tables through the window until shutdown; once the window is full, new UVM tables come from system memory and other tables from the memory below the window, written through BAR1 or PRAMIN. If the setup fails, page tables are written as with `0`. One failure is not caught that way: a GSP-RM message that can be neither read nor skipped stops the driver's connection to GSP-RM, as at any other point of the boot, and the GPU does not come up; load without the parameter then.
- `gp102_events=3` *(default, read-only `0444`)*: GP102 runtime MSI interrupt bitmask (`bit 0` = non-stall GR/CE RM events, `bit 1` = PGRAPH stall service; `0` = disabled). Independent of `live_pci_irq`: set `gp102_events=0` or `1` to disable GP102 MSI PGRAPH stall handling.
- `system_memory_pool_retain_mb=0` *(default)*: Trims cached order-0 system-memory pages on client close so `MemAvailable` stays accurate.
- `wb_highorder_pool_mb=-1` *(default, runtime-writable `0644`)*: Shrinker-backed high-order (orders 4–9) cached WB system-memory pool (`-1` auto = `256` MiB when only live GSP-RM GPUs (Turing+) are present and running an active R620+ release; `0` MiB whenever any pre-GSP GPU such as GV100 is present — including mixed hosts — or on R580/R615 GSP-RM paths such as default `ga10x_gsp=1, ga10x_gsp_rm=580`; `0` = disabled everywhere; `> 0` = explicit MiB cap everywhere). Retained high-order WB chunks are reclaimed under OS shrinker or RMAPI budget pressure, on cap reduction, or on module unload.


## Live `/sys/class/hwmon` Telemetry & Runtime Clock Tuning

Under the target PCI device's `hwmon/` directory, look for a node whose `name` file
reads `nvdriver`. Its presence and the availability of sensor readings are separate checks.
The default non-GPL module build omits both registration and `hwmon_poll_ms`
([SD-5221](STOCK_DIVERGENCES.md#sd-5221-default-non-gpl-module-builds-disable-kernel-hwmon-device-registration)).
Registration also requires kernel `CONFIG_HWMON`. NVML can still report a temperature without a sysfs node.

On GP102 (Tesla P40, GTX 1080 Ti), a registered node can return `ENODATA` from `temp1_input`
before the first GPU open. Reading the file does not start the GPU runtime. Once the runtime is
active, a read can refresh the die temperature subject to `hwmon_poll_ms`
([#3405](https://github.com/nvdriver/nvdriver/pull/3405)).
Treat `ENODATA` as an unavailable sample even after first open. A successful read of `0`
means 0 °C. When reporting a failure, include whether the node exists and when the read occurred
relative to the first successful NVML query ([P40 example](https://github.com/nvdriver/nvdriver/issues/3039#issuecomment-8182774232)).

```sh
# Report board power in microwatts from each nvdriver hwmon node.
for h in /sys/class/hwmon/hwmon*; do
  [ "$(cat "$h/name" 2>/dev/null)" = nvdriver ] || continue
  if [ -e "$h/power1_input" ]; then
    field=power1_input
    source=instantaneous
  else
    field=power1_average
    source=legacy_unqualified
  fi
  value=$(cat "$h/$field" 2>/dev/null) || value=
  case "$value" in
    ''|*[!0-9]*) value=unavailable ;;
  esac
  printf '%s power_uw=%s power_source=%s\n' "$h" "$value" "$source"
done
```

The tuner, GDDR5X VRAM gate and GA10x guest check prefer instantaneous `power1_input` in µW. They select
`power1_average` only when reading `power1_input` returns `ENOENT`. A missing sample (`ENODATA`), a permission
error or a malformed reading leaves a gap. Older drivers can serve a single sample under `power1_average`,
so the tools label that statistic `legacy_unqualified`. A windowed average requires a verified averaging window.

The GDDR5X VRAM gate records the available raw filenames in `hwmon_before` and `hwmon_after` with a
`power_source` label. These observations are diagnostic. The guest GA10x hwmon check requires a positive board
power observation at or below 2 kW, a positive reported cap, and the existing thermal comparison. An expired,
unreadable, or malformed `power1_input` fails that check when the attribute exists.

On Quadro GV100 and Tesla V100 PCIe 16 GiB, `temp1_max` and `temp1_crit` report the board's
slowdown and shutdown thresholds in millidegrees Celsius on the average die temperature scale.
The worker publishes both from the validated VBIOS policy and event registers read during activation.
Reads use the saved limits for that runtime at either polling setting. The files return `ENODATA`
until a valid pair is published and after the worker retires or the device is lost.

On those boards, `temp2_input` reports the calibrated maximum GPU temperature in millidegrees
Celsius and `temp2_label` reads `hotspot`. The runtime worker reads TSENSE provider 6 once per tick.
`temp1_max_alarm` reads the enabled THERMAL_1 comparator level when that event supplies the unique
minimum behind `temp1_max`. It returns 0 for a clear or disabled comparator. Both channels
read from the worker cache and return `ENODATA` when their samples are unavailable. The board
profiles have no verified status for the dedicated shutdown or HBM2 critical threshold, so
`temp1_crit_alarm` and `temp3_crit` are absent.

You can adjust GV100 clocks without reloading `nvidia_rs.ko`.

```sh
# Tune GV100 GPC NAFLL clock live (takes effect within 1 s, no reload)
echo 160 | sudo tee /sys/module/nvidia_rs/parameters/v100_p0_gpc_ndiv   # 1200 MHz
echo 172 | sudo tee /sys/module/nvidia_rs/parameters/v100_p0_gpc_ndiv   # 1290 MHz
```

### PCIe GV100 board and rail power

On Quadro GV100 (`10de:1dba`) and Tesla V100 PCIe 16 GiB (`10de:1db4`), the runtime worker
publishes three read-only inputs in µW from the same PMU COPY_OUT at startup and on subsequent ticks.

| Attribute | Label | COPY_OUT source |
| --- | --- | --- |
| `power1_input` | — | Board total, channel 0 |
| `power2_input` | `pcie_slot_12v` | PCIe slot, channel 3 |
| `power3_input` | `external_12v` | Auxiliary 12 V subtotal, channel 6 |

Reads return `ENODATA` until the worker is ready, on a failed or expired sample, after a confirmed
PMU halt or when the runtime retires. A measured zero is valid. The CPU INA3221 fallback does
not populate these files. The two rail inputs also require a matching VBIOS sensor layout,
polling mask, three 5 mΩ shunts and verified sum relationships. Each rail can be unavailable
independently. The external subtotal includes both auxiliary shunts. Both reference boards have
one board-side auxiliary socket, and the port-to-pin wiring remains unverified. The slot and
external readings sum to board power within one complete acquisition. Separate reads can cross
acquisitions. The opt-in current and voltage pin channels are independent.

On these two boards, `power1_average` remains present and returns `ENODATA` because the
averaging window is unknown. Other providers retain their legacy behavior.

`energy1_input` is absent. For NVML compatibility, RM control `0x2080a613` reports a
worker-lifetime estimate in millijoules. The estimate skips gaps longer than one second.
See [SD-3278](STOCK_DIVERGENCES.md#sd-3278-gv100-and-legacy-maxwellpascal-energy-counter-0x2080a613-integrates-runtime-worker-power-readings-instead-of-reading-pmu-energy-channels).

`power1_cap` reports the configured override or VBIOS/default target in µW. The GV100 governor
can use a lower per-tick target derived from input and memory power limits. Both the read-only
hwmon cap and the replacement RM limit reply stay at the configured target during those reductions.
See the [GV100 PCIe power qualification](../tests/offline/fixtures/power_provenance.md#live-pcie-gv100-power-qualification).

### Read-only telemetry CLI (`tools/nvdriver_status.py`)

Without arguments the tool prints version information. Choose one mode for JSON with
`schema_version: 1`. Start with discovery, then use a full lowercase PCI address (BDF) from the result.

```sh
python3 tools/nvdriver_status.py --discover
python3 tools/nvdriver_status.py --thermal 0000:04:00.0
```

These four **sysfs and hwmon modes** (`--discover`, `--hbm2`, `--thermal`, `--vram`) skip NVML and never open GPU device nodes.
`--pcie-link` is not zero-wake: it reads PCI link attributes without a runtime power-state check, so on a
suspended GPU or behind a D3cold upstream bridge the read may wake the device.

| Mode | What it reads |
| --- | --- |
| `--discover` | Saved [driver status](DRIVER_PROFILES.md#driver-status-in-sysfs), [PCI binding status](DRIVER_PROFILES.md#pci-binding-status-in-sysfs), runtime power state and hwmon index for GPUs bound to nvdriver. |
| `--pcie-link <BDF>` | Negotiated speed and width from Linux PCI sysfs, even without an nvdriver binding. |
| `--hbm2 <BDF>` | Cached HBM2 junction temperature in millidegrees Celsius. |
| `--thermal <BDF>` | Cached GPU hotspot temperature and slowdown alarm. |
| `--vram <BDF>` | [Client VRAM](DRIVER_PROFILES.md#client-vram-in-sysfs) usage, usable and reserved capacity, and largest free extent in bytes. |

If permissions block discovery, check `errors` alongside the devices listed (exit 1).

`python3 tools/collect_field_report.py --telemetry <BDF>` opts into the HBM2 and VRAM reads
(zero-wake) and the PCIe link read, which carries the same wake warning as `--pcie-link`.
Repeat the option for additional devices.

Only the **opt-in NVML mode** (`--pcie-counters <BDF>`) loads `libnvidia-ml.so.1` through
`tools/nvdriver_pcie_counters.py` in a subprocess with a five-second timeout. It requires
an active NVML runtime, opens GPU device nodes and can wake a suspended GPU. It reports
PCIe transmit and receive throughput (KiB/s), replays and volatile corrected and
uncorrected DRAM ECC counts.

The HBM2, thermal, VRAM and counter modes require an nvdriver binding on a verified
PCIe GV100 board, either Quadro GV100 (`10de:1dba`) or Tesla V100 PCIe 16 GiB (`10de:1db4`).
They exclude Tesla V100 PCIe 32 GB (`10de:1db6`), Tesla V100 SXM2 (`10de:1db1` and `10de:1db5`)
and GSP-RM profiles. These modes require
`power/runtime_status` to be `active` and discard samples across binding or resume changes.
Check each [v1 sample](../tests/offline/fixtures/nvdriver_status_v1.md) even on exit 0.
A measured zero is valid. Gaps carry `value: null` and a `state` such as `unavailable` for `ENODATA`.

`python3 tools/compare_hbm2.py --paired-capture saved-pair-probe.json` compares `temp3_input`
with [saved RM channel 28 readings](../tests/offline/hbm2-comparison.md) offline.
