# Driver profiles (GMCAPI-generation GSP-RM: 615.71.09 and later)

nvdriver is written for two generations of GSP-RM on the GA10x path:

- **580.178.04** (default): the classic queue framing with checksums, `GET_GSP_STATIC_INFO`, the 580 RM API.
- **The GMCAPI generation** (615.71.09 and later): MCTP/NVDM queue elements with register-held counters, GMCAPI
  `GSP_INIT` carrying NVKV system and static info, `EXEC_HS_BINARY`, and the release's own RM API and UVM
  interface.

The GMCAPI procedure is written once (`gpu/gsp_gmc.rs`, `gpu/msgq_gmc.rs`, `gpu/nvkv.rs`, `gpu/class_list_gmc.rs`,
`gpu/fb_heap_gmc.rs`, `rmapi/abi.rs` with `Abi::Gmc`, the kernel's GA10x path). What one release differs in while
that procedure stays the same is a **driver profile** (`src/nvidia/src/profile.rs`, `DriverProfile`).

580.178.04 stays the default. The kernel's GA10x path (`ga10x_gsp=1`) boots the GMCAPI generation on AD10x (and TU10x/TU11x, see below) when
`ga10x_gsp_rm` selects a profile ([Selecting a profile](#selecting-a-profile)).


| Part | Source in the release |
|---|---|
| version, build identity, changelists | `version.mk`, `nvBldVer.h` (open-kernel build: `changelistNumber` 0) |
| firmware names | `nvidia/<release>/gsp_{tu10x,ga10x}.bin`, `ucodes_{tu10x,ga10x}.bin` (container of the GPU); GB20x FMC and bootloader names from `analysis/driver-profiles/<release>/gb20x-firmware.json` when the release has one ([Adding a release](#adding-a-release)) |
| layouts: queue parameters, `GSP_ARGUMENTS_CACHED`, GMCAPI limits and errors, `GspLoadExecHsBinaryParams`, RM blocks the kernel side fills (`NV_CHANNEL_ALLOC_PARAMS`, KGR info, device info table, `GR_GET_INFO_V2`) | headers compiled with the tree's own Makefile flags (`tools/gmc_facts.py`) |
| NVKV keys, engine map, GMCAPI command table | `interface/gmcapi/*.h`, `gpu_engine_type.c`, `gmcapi_table.h` (`tools/gmc_keys.py`) |
| RM API tables (methods, NVOC ancestry, resources) | the open-kernel `nv-kernel.o_binary` (`tools/decode_rmapi_tables.py`) |
| CPU-RM class database per AD10x / TU10x/TU11x chip (and GB20x when extracted) | `generated/g_gpu_class_list.c` (`tools/gmc_class_db.py`) |
| UVM routes that differ from 580, removed ioctls | `uvm_ioctl.h`, `uvm.c` |
| RUSD sizes, commands, poll intervals; registry defaults | `cl00de.h`, `ctrl2080*.h`, `nvrm_registry.h`, `nv-reg.h` |
| oracle vectors | NVIDIA's own functions compiled from the tree (`tools/oracle_gmc_*.py`) |

Profiles live side by side: `src/nvidia/src/profile/v<release>.rs` with `v<release>/{tables,class_db,keys}.rs` and
`v<release>/vectors/*.rs`, all generated; `profile/gmc_keys.rs` (the key struct, the union of every profile's keys;
a key a release lacks is a never-matching sentinel) and the `PROFILES` registry in `profile.rs` are generated too.
A `tables.rs`, `class_db.rs` or `keys.rs` whose generated code is identical to an older profile's (the header and the
RM object's digest aside) is a `pub use` of that profile's statics, so the module keeps one copy of the data;
`generate` lists each such alias.
The extracted facts are kept in `analysis/driver-profiles/<release>/` (JSON), so `generate` needs no source tree.
Where the checkout has no `src/nvidia/src/profile.rs` yet, `add` publishes the extracted facts and leaves the
Rust step out (it says so); `generate` refuses to run there.

## Selecting a profile

Module parameter `ga10x_gsp_rm` (string; it needs `ga10x_gsp=1`, without which the module warns and keeps 580):

- `580` (default): the 580.178.04 path, no profile.
- `<release>`, e.g. `615.71.09`: that profile.
- `<major>`, e.g. `615`: the newest compiled-in profile of that major.
- `auto`: the newest compiled-in profile whose `nvidia/<release>/gsp_ga10x.bin` and `ucodes_ga10x.bin` are both
  installed; without one, the 580 path. The files are looked up, not loaded, where `request_firmware()` reads them
  directly: `firmware_class.path` when set, `/lib/firmware/updates[/<kernel release>]`,
  `/lib/firmware[/<kernel release>]`, as the loader opens them: absolute paths from the root of userspace's init;
  from Linux 7.3 a relative `firmware_class.path` from init's working directory. `auto` does not know the GPU: it is
  chosen at module load, before any GPU is probed, and every GPU then boots the chosen release from its own
  container. An installed TU10x pair (`gsp_tu10x.bin`, `ucodes_tu10x.bin`) never makes `auto` select a release, so it
  cannot move an AD10x that boots on the 580 path to a release it has no firmware for. A Turing GPU boots the
  release selected by any form (`<release>`, `<major>`, or `auto` by an installed GA10x pair) from that release's
  TU10x container, and fails its first open if that pair is not installed; under `auto` with no GA10x pair installed
  nothing is selected and it stays on 580.

A release without a profile keeps the 580 path and logs the pipeline command. The selected profile is logged at
load (`nvidia_rs: ga10x_gsp_rm=...: driver profile <release> (firmware installed: GA10x pair yes|no, TU10x pair
yes|no)`), with a warning when its report still has open items and, for an explicit `<release>` / `<major>`, when
neither pair is installed (the profile is selected anyway: the firmware is loaded at the first open). The GPU is not known at load, so a profile that names GB20x FMC and bootloader
files is selected without them too, with a warning that a GB20x GPU's first open fails until they are installed
(under the names the profile gives, e.g. `nvidia/gb202/gsp/fmc-620.73.04.bin` and `bootloader-620.73.04.bin`). No driver
package installs them: extract them from that release's open kernel module with `sudo python3
tools/extract_gsp_boot_ucode.py --rm-object /usr/src/nvidia-<release>/nvidia/nv-kernel.o_binary --chip gb202 --suffix
<release>`. Under
a profile that names none, GB20x boots with the 580 files, `fmc-580.bin` and `bootloader-580.bin`.

For RPC comparisons, use the exact release: `615.71.09`, `620.73.04`, `620.85.02`, and `621.73.03` each use
their own `analysis/driver-profiles/<release>/rpc.json` via the compiled profile. The module parameter
`ga10x_gsp_rm=620` currently selects `620.85.02`; use `ga10x_gsp_rm=620.73.04` to select the older profile.
Without an active profile, the RPC interface comes from `analysis/gsp-rpc/580.178.04.json`.

The profile sets the RM API interface of the whole module, as a stock driver serves one release: every GPU it runs
is then booted with that release's GSP-RM, which nvdriver's GMCAPI path does on AD10x and GB20x, and
on TU10x/TU11x when the profile's OGKM Turing Booters match a bundled set (`Firmware::tu_booters`: 615.71.09 →
`V580_178_04` in `ucode/`; 620.73.04 / 620.85.02 / 621.73.03 → `V580_196_07` in `ucode/580.196.07/`, by
content match — no per-release Booter copy). Turing GSP-RM also asks for `EXEC_GENERIC_BOOTLOADER`. 615 Turing has
run on one RTX 2080, and so has 620.73.04, with builds that preceded this code's final form, which is checked offline
only: build `62652723c` (this code on a local base) booted it and ran `nvidia-smi` and CUDA; the display manager's
greeter ran with `0567550e7`, which additionally carries RPC layout changes that are not part of this code.
Turing under 620.85.02 / 621.73.03 is offline-only (see `docs/PARITY_AND_UNLOCKS.md`). A machine with other GPUs keeps `ga10x_gsp_rm=580`. With a profile,
`rmapi::abi::current()` is `Gmc`, and `/proc/driver/nvidia/version`, the `auto` driver version, the firmware names
and the RM API all follow it.

### Driver status in sysfs

The following read-only files under `/sys/bus/pci/drivers/nvidia_rs/` report saved driver state before the first GPU
open. Each read returns one newline-terminated value and does not access the GPU or firmware.

| File | Value |
|---|---|
| `selected_profile` | The selected profile release, for example `615.71.09`, or `r580` for the built-in path. Selection can succeed before firmware is installed or booted. |
| `configured_major_supported` | `1` if the configured userspace major passes the version check used by RM opens, otherwise `0`. Check the installed libraries separately. |
| `standard_nodes_registered` | `1` if nvdriver registered both the control and GPU ranges on major 195 through either registration path, otherwise `0`. Check device files and permissions separately. |
| `owns_nvidia_procfs` | `1` if nvdriver created `/proc/driver/nvidia`, otherwise `0`. For example, stock may own this directory on a mixed-driver host. |

### PCI binding status in sysfs

The read-only files under `/sys/bus/pci/devices/<BDF>/nvdriver/` report saved state on a bound GPU, including
before its first open. Each file returns one newline-terminated value. Rediscover the binding after removal or
rebind. Reads of separate files can straddle a transition.

| File | Value |
|---|---|
| `chip_id` | Hexadecimal chip identifier from the probe's saved architecture and implementation, such as `0x140` for GV100. |
| `diagnostic_only` | `1` for bindings limited to diagnostics, otherwise `0`. |
| `rtd3_armed` | `1` if the driver armed runtime autosuspend at probe, otherwise `0`. Use Linux `power/runtime_status` for current runtime power state. |
| `system_resume_failed` | `1` while the PM state records an unresolved failure to restore D0 during system resume, otherwise `0`. |
| `resume_count` | Decimal count of system and runtime resume transitions committed by `PmState` since bind. It excludes GA10x saved-session sleep restores that bypass `PmState`. The counter wraps at 32 bits. |
| `aer_recovering` | `1` while the driver holds its PCI error recovery gate closed, otherwise `0`. |
| `worker_state` | `stopped` before startup or after retirement, `starting` while startup is in progress, `started` after the worker reports readiness, or `stopping` while retirement is pending. An unknown saved state returns `ENODATA`. |
| `bar1_static_bytes` | Verified contiguous static BAR1 mapping of VRAM from offset zero for the current runtime. Decimal bytes, including zero for GV100's sparse dynamic BAR1. |

Reading `worker_state` uses a saved software snapshot. It can report `started` while the worker is parked.
Use `system_resume_failed` and `aer_recovering` for their respective recovery flags. Firmware health and
telemetry freshness need separate evidence.

Reading `bar1_static_bytes` uses saved state and can be done without waking the GPU. A full-aperture GV100
publishes its verified initial mapping or the verified extended length when available. The read returns
`ENODATA` before first open, while suspended, during PCI error recovery or retirement, after invalidation,
and on runtimes without a verified publisher, including GSP. The PCI group goes away on unbind.
Callbacks without a bound owner return `ENODEV`. DMA-BUF access continues to use its independently enforced BAR1 ceiling.

### Client VRAM in sysfs

The same PCI binding directory exposes five additional read-only files for the Quadro GV100
(`10de:1dba`) and Tesla V100 PCIe 16 GiB (`10de:1db4`). Each read returns one unsigned decimal value
and a newline. A missing publication or a runtime that is starting, retiring, suspended or recovering
returns `ENODATA`. These files use saved allocator state and are independent of `/proc/driver/nvidia` ownership.

| File | Value |
|---|---|
| `vram_total_bytes` | Effective VRAM capacity after ECC and configured limits, in bytes. |
| `vram_heap_total_bytes` | Capacity of the allocatable client heap, in bytes. |
| `vram_heap_free_bytes` | Unallocated bytes in that heap. |
| `vram_largest_free_bytes` | Largest contiguous free extent in that heap, in bytes. |
| `vram_snapshot_seq` | Nonzero even revision of a committed publication, unique while the module remains loaded. |

Pin the binding's `nvdriver` directory and open the files relative to that directory. Read the revision,
the four byte counts and the revision again. Accept equal revisions from the same binding and require
`largest_free <= heap_free <= heap_total <= total`. Retry once on a revision change or `ENODATA`, then report
the data as unavailable. After rebind, open the directory again. Client usage is `heap_total - heap_free`.
Reserved capacity is `total - heap_total`. Zero is valid for a byte count.

## Adding a release

On a machine that has the release's `.run` and network access to GitHub, with `gcc`, `gdb` (UVM struct layouts),
`rustfmt` and, unless the tables are given with `--rmapi-tables`, the Python module `pyelftools` installed (`add`
checks them first and names what is missing):

```sh
git clone --branch <release> https://github.com/NVIDIA/open-gpu-kernel-modules /path/to/ogkm-<release>
python3 tools/driver_profile.py add --ogkm /path/to/ogkm-<release> --run NVIDIA-Linux-x86_64-<release>.run \
    --run-sha256 <NVIDIA's published sha256 of the .run>
```

(`--nv-kernel <.run>/kernel-open/nvidia/nv-kernel.o_binary` or `--rmapi-tables <json>` instead of `--run`.)
`--run` unpacks the installer with its own `--extract-only`, which executes the installer's shell code as the
calling user: use only a `.run` downloaded from NVIDIA. `--run` therefore needs `--run-sha256`: `add` copies the
file, hashes the copy, refuses it before execution when the digest differs, runs only the copy it hashed, and
records the digest in `sources.json`. (`--nv-kernel` and `--rmapi-tables` run nothing from the release.)
With none of the three, `add` re-extracts a release that is already there from its tree on the RM API tables it
published, and keeps the `.run` and firmware records of `sources.json` when they name the same RM object (use this
after nvdriver's code changed what it cites or uses, e.g. to refresh `references.json`). Both are reused only when
they are those of a completed `add` (the digests its `facts.json` generation record gives them); after an
interrupted one the inputs are needed again.
`add` extracts every fact, runs the oracle tools into the profile's `vectors/`, renders the Rust (where the
checkout has `src/nvidia/src/profile.rs`; otherwise it says that this step was left out), and writes the report
`reports/driver-profiles/<release>.md` and `reports/driver-profiles/<release>.json` when there is a comparison base.
Both `add` and `report` use the release selected by `--base`, or the previous profile when `--base` is omitted.
Both write to the same release-named paths regardless of the base. A re-`add` whose publication fails part way
puts the release's previous files back; concurrent `add` runs publish one at a time (a lock on
`analysis/driver-profiles`), so a rollback never undoes another run's files. It stops with `MISSING ...` when the
release changed a structure or a function a profile value is read from: that is code to port first.

`add` does not look for GB20x boot files. For a release whose GSP-RM boots GB20x through the FMC, write
`analysis/driver-profiles/<release>/gb20x-firmware.json` before `generate`. Both paths are relative to the
firmware search directories: `{"fmc": "nvidia/gb202/gsp/fmc-<release>.bin", "bootloader":
"nvidia/gb202/gsp/bootloader-<release>.bin"}` (620.73.04's is the example). Without it the profile names no GB20x
files and requests the family-specific 580 paths instead. If the profile names a file and the firmware loader
cannot find it, the driver does not retry the 580 path.

The tree passed to `--ogkm` is trusted input: `add` compiles and runs probes and NVIDIA's reference functions
from it as they are, so use a clean clone of NVIDIA's tag for the release (`git status` empty), not a working
tree with local changes. `add` checks the exported control methods of the RM API tables against the NVOC exports
compiled from the tree: every class the tables carry methods for has exactly the tree's, and every class they
name (resource list, class definitions, ancestors) that exports methods in the tree carries them. The resource
list and the class ancestry themselves are taken from the binary as decoded (they depend on its build
configuration, e.g. debug-only classes) and are not compared with the tree.

`facts.json` carries a generation record: the sha256 of every data file and oracle vector one `add` wrote. It is
written last, and `releases()` (so `generate` and `report`) refuses a release whose files do not match it, as an
interrupted or overlapping `add` leaves them; run `add` for that release again.
The record lists the data files of nvdriver's own generation (`GENERATION_DATA` in `tools/driver_profile.py`), so a
release that a checkout of an earlier nvdriver extracted (before `rpc.json`, say) is refused the same way, and with
it every `generate` and `report` that reads it. `add` of one release does not refresh the others: re-`add` each such
release from its own clean tree (the inputs of a completed `add` are reused, see above) before the next `generate`.
In a checkout without the Rust profile module the vectors may be absent; the report then lists each one as
not compared, and a key or control change whose use in nvdriver's code cannot be looked up there as blocking.

The report lists, per section, what changed:

1. **Data carried by the profile**: nothing to do.
2. **Invariants**: constants the GMCAPI code is written against (MCTP/NVDM framing, RPC function and event numbers,
   GMCAPI command IDs, the shared 620 constants) changed: code needed.
3. **Oracle vectors**: NVIDIA's reference code behaves differently on the scripted inputs (msgq, element framing,
   NVKV, static info, system info, GMCAPI dispatch, HS binary and generic bootloader handlers): compare, REA, port.
4. **GMCAPI keys and commands**: keys nvdriver uses that were dropped or changed, new system-info keys (does stock
   send them?), changed GMCAPI commands.
5. **RM controls nvdriver answers itself** whose table entry changed.
6. **UVM ioctls** added or removed, or whose number, parameter layout or dispatch (needs a VA space, heap
   parameters) changed (the routes are in the profile; the handlers are not).
7. **Reference functions** nvdriver cites (`kgsp*_IMPL`, `_kgsp*`, ...) whose body changed (`body_sha256` in
   `references.json`: comments removed and whitespace collapsed outside string and character literals, which stay
   as written; a release extracted before that field compares its older digest).
8. **GSP-RM RPC interface** (`rpc.json`, `tools/gsp_rpc_profile.py`, `crate::gpu::gsp_event`): RPC functions
   nvidia_rs sends with a fixed number that were renumbered or removed, event handlers of `_kgspProcessRpcEvent` that
   are new or whose body changed, request layouts nvidia_rs encodes, and what `kgspInitRm` sends once GSP-RM answers.
   The 580.178.04 interface built into nvdriver is `analysis/gsp-rpc/580.178.04.json`
   (`src/nvidia/src/gpu/gsp_event_base.rs`, `python3 tools/gsp_rpc_profile.py --base [--check]`).

The first profile (615.71.09) has no earlier profile, so it has no report: its open items are the invariants and
section 8 against the 580.178.04 RPC interface built into nvdriver (`analysis/gsp-rpc/580.178.04.json`), closed in
its own `reviewed.json`. Every later profile inherits them through `open_items`. No report file is written for it:
`python3 tools/driver_profile.py report 615.71.09` prints each of these items with its id, its evidence digest and
whether a review closes it.

Every item of sections 2 to 8 is ported REA-first (AGENTS.md section 1) or found not to matter, then closed by
adding its id to `analysis/driver-profiles/<release>/reviewed.json`
(`{"<id>": {"evidence": "<digest from the report>", "note": "what was done, commit"}}`) and running
`python3 tools/driver_profile.py generate`. The digest covers the data the item was raised on: when a re-extraction
or another base changes that data, the decision no longer closes the item and it is open again. Until then the profile's `open_items` is non-zero and the
driver warns when it is selected. The warning points at the release's report and its base's (an item a release inherits is
listed in the report of the release that raised it and closed in that release's `reviewed.json`); for the first
profile, which has no report, at `python3 tools/driver_profile.py report <release>`, which then only prints its items.
It does not suggest regenerating a later profile's report: `report` without `--base` compares against the
predecessor and would replace a report made against another base.

A report compares a release with its base only. What is still open in the base's report (and, in turn, its base's)
is open in the release as well: `open_items` adds those items, each id once, and they are closed in the
`reviewed.json` of the release whose report raised them (for 621.73.03's inherited items, 620.85.02's or 615.71.09's), not in the
release's own. For example, 621.73.03 against 620.85.02 lists no blocking item of its own (4 data and 1
informational hardware line). All four compiled-in profiles (`615.71.09`, `620.73.04`, `620.85.02`, `621.73.03`)
currently have `open_items: 0` offline, while bare-`master` silicon trial runs are to be recorded in
[docs/PARITY_AND_UNLOCKS.md](PARITY_AND_UNLOCKS.md).

Then: `python3 tools/driver_profile.py generate --check` (also run by `make check`; it reports a profile whose
Rust files do not match its data and report, e.g. after a `report` or `add` that stopped before `generate` ended),
`cargo test --workspace`, `make modules`, and the full gate `sh tools/validate_all.sh` (every step, the `live` one
included: AGENTS.md section 1.5). The offline gate `prepare` runs (`validate_all.sh --offline`) does not replace it.
The offline gate includes EDU guest boots. Before running `prepare`, install BusyBox
(the initramfs builder prefers `busybox.static` when available) and ensure
`qemu-system-x86_64`, `flock` (util-linux or BusyBox), `ldd`, `cpio`, and `gzip` are on PATH.
Package names depend on the distribution. The initramfs builder requires `ldd`
even when BusyBox is static.

The guest boots use KVM by default. The current user needs read/write access to
`/dev/kvm` (for example, via the `kvm` group), or authorization to run QEMU
non-interactively via the existing `sudo -n -u <user> -g kvm` fallback.
For software emulation without KVM, set `NV_RS_VM_ACCEL=tcg` when running `prepare`.
Both acceleration modes also need a non-empty kernel image matching the guest module build.
The initramfs builder tries `/usr/lib/modules/$(uname -r)/vmlinuz`, then
`/boot/vmlinuz-$(uname -r)` if readable, and otherwise uses `sudo -n cat` for the latter.
If those paths are unavailable or unreadable, set `NV_RS_VMLINUZ` to a readable matching image.

Only then a trial on the card: `bash tools/ada_single_gpu_trial.sh prepare` on the stock driver of the release, then
`sudo GSP_RM=<release> bash tools/ada_single_gpu_trial.sh run` (one AD10x GPU; the script's header says what it does
and needs before it touches the card). With the default `NO_REBOOT=0` the script restarts the machine through sysrq
(sync, read-only remount, restart) when the trial finishes, and its watchdog does the same when the run overruns.
For a run watched over SSH, use `sudo NO_REBOOT=1 GSP_RM=<release> bash tools/ada_single_gpu_trial.sh run` (after
`sudo`, which does not pass the caller's environment on): neither the script nor its watchdog restarts the machine, and
the operator restarts with `sudo bash tools/ada_single_gpu_trial.sh reboot`. `NO_REBOOT=1` covers those two restarts
only: a kernel panic still restarts the host after 30 seconds, through the `panic=30` the script requires on the
kernel command line. `GSP_RM` takes `580` or the release of any compiled-in profile (a major alone when exactly
one profile of it is compiled in); the firmware and userspace checks follow that release, so a new release needs no
change to the script.

The Stage 1 desktop scripts (`tools/install_desktop_boot.sh` and `tools/reload_stage1.sh`, through
`tools/desktop_release.sh`) need no change for a new profile: they accept the installed release (or
`NV_RS_DRIVER_VERSION`) when it is 580.x or exactly the release of a profile compiled into the tree, and refuse any
other, naming the profiles they know. A profile counts as compiled in when its file
(`src/nvidia/src/profile/v<major>_<minor>_<patch>.rs`) exists and the registry (`src/nvidia/src/profile.rs`, written
by `tools/driver_profile.py generate`) compiles it in. The scripts take that list from
`python3 tools/driver_profile.py registry`, which prints the releases of the registry's generated profile block and
refuses the block unless it is exactly what `generate` writes for them, as code (not inside a comment or string, no
attribute before it). A hand edit there (a comment, a `#[cfg(...)]`, another layout) makes the scripts accept no
profile release until `generate` runs again. `make modeset-bridge` and
`tools/stock_abi.py` look at the file names only, so a profile file added by hand without a registry entry counts for
them and not for the desktop scripts (rustc does not compile it). The registry says what a build of the checkout
has; the module that is installed or loaded may come from another build. `generate` therefore also writes
`kernel-open/nvidia/nv-rs-profiles.h`, which `nvidia_rs.ko` states as `modinfo -F nv_rs_profiles` (the compiled-in
releases, oldest first), `modinfo -F nv_rs_profile_chips` (the chip families each of them accepts; an accepted
family need not have booted on hardware yet: `docs/PARITY_AND_UNLOCKS.md` has the runs) and
`modinfo -F nv_rs_profile_gb20x_fw` (the GB20x bootloader and FMC each of them requests; none: 580's). Install and
reload refuse a staged `nvidia_rs.ko` that does not list the release, or not this GPU's family for it, or whose GB20x
files are not installed, before they change anything. Set `NV_RS_PCI_TARGET` to the GPU's PCI address first: the
default is `0000:01:00.0`, and when no device can be read there, the checks of the family and of the boot files are
skipped. With `NV_RS_ALLOW_MISSING_FW=1` missing boot files only give a warning, and the GPU may then fail to start.
Build the bridge for the release first
(`make modeset-bridge NV_RS_MODESET_RELEASE=<release>`); the release's GSP-RM firmware in
`/lib/firmware/nvidia/<release>/` must be installed by its own driver: `gsp_tu10x.bin` and `ucodes_tu10x.bin` for
Turing and GA100, `gsp_ga10x.bin` and `ucodes_ga10x.bin` for later GPUs.

## Checklist: a new release, through to evidence

The steps above in the order they are done. Each one needs the ones before it (the optional desktop step aside);
when a step fails, the list stops there.

1. **Extract.** `python3 tools/driver_profile.py add` from a clean clone of NVIDIA's tag for the release
   ([Adding a release](#adding-a-release)). Done when `add` ends without `MISSING` and has written
   `reports/driver-profiles/<release>.md` when there is a comparison base. For the first profile without a base,
   `add` prints `first profile: no report`; use `python3 tools/driver_profile.py report <release>` to list its
   review items on stdout. A `MISSING` is code to port first (AGENTS.md section 1), then `add` again.
2. **GB20x boot files**, only when the release's GSP-RM boots GB20x through the FMC:
   `analysis/driver-profiles/<release>/gb20x-firmware.json`, before `generate`.
3. **Close the report.** Every item of sections 2 to 8, the inherited ones included, is ported REA-first or found not
   to matter, and closed in the `reviewed.json` of the release whose report raised it. Done when
   `python3 tools/driver_profile.py generate` writes `open_items: 0` into
   `src/nvidia/src/profile/v<major>_<minor>_<patch>.rs`, so the module no longer warns at load that items are not
   ported. A profile with open items can be built and tried, but nothing it runs counts as parity.
4. **Offline gates.** `python3 tools/driver_profile.py generate --check`, `cargo test --workspace`, `make modules`,
   then every step of `sh tools/validate_all.sh`, the `live` one included. Done when the module's
   `modinfo -F nv_rs_profiles` lists the release.
5. **Trial on the card.** Install the release's own driver (it provides the GSP-RM firmware and the userspace the
   trial uses), then `bash tools/ada_single_gpu_trial.sh prepare` while that driver is loaded. This records the
   stock reference of the same release; a reference recorded on another driver is not compared, and the run says so.
   Two things stop `prepare` during the reference run (`ABORT:`): a step that timed out, and the kernel health check
   after each step (a new stop taint or a stuck driver task: `kernel unhealthy ...; do not open /dev/nvidia* again in
   this boot`). After either, follow AGENTS.md section 2 before anything opens `/dev/nvidia*`; after the health stop,
   nothing may until a reboot, and `prepare` runs again only after one, since each run takes a new taint baseline and
   would not see the earlier stop. Any other failure of the stock parity suite does not stop `prepare`: check its
   output for `WARN: reference parity run failed`, and read `reference-parity.err` beside `reference-parity.json` in
   `~/nvdriver-baseline/nvrs-ada` (`$NVRS_BASE/nvrs-ada`). That reference is empty or partial and proves nothing; run
   `prepare` again once the cause is fixed. Then
   `sudo GSP_RM=<release> bash tools/ada_single_gpu_trial.sh run` in the test boot, and
   `bash tools/ada_single_gpu_trial.sh report` after the next normal boot. `result=pass` in `summary.txt` only says
   every step completed. Compare the run's `parity.out` with `reference/reference-parity.json` (every check and
   digest) and write down each difference.
6. **Desktop (optional, display GPU).** Build the modeset bridge after `prepare`, whose `make clean` removes it:
   `make modeset-bridge NV_RS_MODESET_RELEASE=<release>` with the release's own driver installed, so that its
   conformance check compares the bridge with the symbols and CRCs of that stock release. Then
   `tools/install_desktop_boot.sh` adds the entries for Stage 1 and Stage 2; the scripts need no change. Stage 2 does
   not need the bridge, but a driver profile's install refuses without a matching one.
7. **Evidence.** Record the run in `docs/PARITY_AND_UNLOCKS.md` next to the GPU's architecture:
   - the release and the GPU;
   - the commit the module was built from, and whether the tree was clean;
   - the steps that ran;
   - every difference to the stock reference;
   - what has not run (for example a second boot after suspend and resume).

   Keep the stock reference and the replacement driver's run apart as separate evidence categories (AGENTS.md
   section 1). The tarball from `report` contains the GPU's UUID in its captures and `nvidia-smi` output: share it
   privately, and quote only what the entry needs. A release whose form on master has not run on a card counts as
   verified offline only, even when an earlier build of it has.

## Regenerating

```sh
python3 tools/driver_profile.py generate            # re-render every profile from analysis/driver-profiles/*
python3 tools/driver_profile.py generate --check    # fail when a rendered file is stale (also run by make check)
python3 tools/driver_profile.py report 620.85.02 --base 615.71.09
python3 tools/driver_profile.py r580-heap --ogkm "/path/to/ogkm-580.178.04"
```

For `report`, omit `--base` to use the previous profile. Replace the example
checkout path with your local 580.178.04 source tree. Add `--check` to the
`r580-heap` command to compare against the existing JSON without rewriting it.

`r580-heap` writes `analysis/r580_fw_heap.json`, the 580.178.04 `gsp_fw_heap.h` inputs of the no-profile heap
(`R580_FW_HEAP`), compiled from that header alone: 580 has no GMCAPI headers for a full `add`.
