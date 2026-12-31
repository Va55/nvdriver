# Driver benchmark

Capture from the repository root on Linux with Python 3.10 or newer, an NVIDIA GPU,
and a working driver with its userspace CUDA library (`libcuda.so.1`). The
regular tests use Python’s standard library and the CUDA driver API. The
command-timing tests use `nvidia-smi` and `vulkaninfo` if they are installed.
Use `--libcuda /absolute/path/to/libcuda.so.1` to select a specific library.

## Capture and compare

1. With the stock driver active, run:

   ```sh
   python3 tools/driver_bench.py run --out stock.json
   ```

2. Boot or start the same machine or GPU guest with nvdriver active. Follow the
   installation and rollback instructions for your distribution and the GPU
   bring-up guide. Use the same physical GPU, kernel, CUDA userspace, benchmark
   checkout, and run options on both drivers. Keep the GPU idle before both runs.
   On a multi-GPU machine, `--pci-bdf 0000:01:00.0` selects a physical PCI address.
   [Install and rollback](INSTALL.md) · [GPU bring-up](GPU_BRINGUP_GUIDE.md)

   ```sh
   python3 tools/driver_bench.py run --out nvdriver.json
   ```

3. With both raw schema-1 captures available, compare them from the repository
   root on a Unix-like system with Python 3.10 or newer (including the standard
   library's `fcntl` module). The comparison also works on macOS and does not
   require an NVIDIA GPU or CUDA.

   ```sh
   python3 tools/driver_bench.py compare stock.json nvdriver.json
   ```

Use `run --quick` for three repetitions and a shorter per-test deadline.
The full run uses ten repetitions by default. `run --list` lists the tests and
`run --help` describes each option. Repeat `--only NAME` or `--skip NAME` to
select or omit several tests. `--reps N` changes the sample count and
`--timeout S` limits each test, including all its repetitions. Ctrl-C saves an
incomplete capture. A timed-out worker stops the run and retains completed
samples.

Use `run --only managed_untouched` to measure allocation and free latency
separately for a 64 MiB managed range that neither the CPU nor GPU touches.

### GPU access to pageable memory (HMM)

Start with `run --only hmm_16_mib --quick`. The test requires pageable memory
access without host page tables. It skips GPUs that lack this support or use
host page tables (ATS). No CUDA toolkit or root access is required.

For a before/after comparison, run the capture once on each driver build,
changing the output filename on the second run. Keep the GPU, kernel, CUDA
userspace, migration setting and competing workloads the same.

```sh
python3 tools/driver_bench.py run --only hmm_16_mib --reps 100 --timeout 120 --out before.json
python3 tools/driver_bench.py compare before.json after.json
```

The other opt-in sizes are `hmm_1_mib`, `hmm_64_mib` and `hmm_256_mib`.
Allow more time for large ranges on drivers with slow fault handling.
Each size runs complete warmup trials for at least half a second to reduce the
effect of GPU clock changes after idle. Each warmup and measured trial gets a
fresh private anonymous mapping. Timings cover launch through context
synchronization. The kernel reads each 32-bit word, adds `0x01010101` and
writes it back. The three results in microseconds are

* `first_touch_us` for the first GPU access to untouched pages
* `retouch_us` for the same operation again without an intervening CPU access
* `after_cpu_write_us` for the same operation after the CPU rewrites the range

Metric names include the size, for example `hmm_16_mib_first_touch_us`. The CPU
checks every byte after the first two passes together and again after the third.
Mapping, CPU reads and writes, validation and teardown are outside the timings.
An incorrect result invalidates all three samples for that trial.

Compare first-touch median and p95 alongside retouch and CPU-write results.
These are end-to-end latencies including GPU work and launch overhead. They
cannot identify individual fault service times or prove page residency.
`driver.hmm_migration` records the configured `uvm_hmm_migration` (nvdriver)
or the inverse of `uvm_disable_sam_migration` (stock). Compare leaves different
settings unranked. If both are `unknown`, confirm the settings separately.

### Match the GPU startup state

On stock Linux drivers, the first open of an idle GPU can initialize it and
closing the last client can release that state. An already-initialized
nvdriver GPU can therefore look much faster in `init_us`,
`init_first_context_us`, `smi_wall_us` and `vulkan_wall_us`. For a like-for-like
warm comparison, enable stock persistence with `sudo nvidia-smi -pm 1`
(add `-i <GPU>` on a multi-GPU host), or configure `nvidia-persistenced`
to keep the selected GPU initialized. Run both captures with
`--gpu-state initialized` if you know both GPUs start initialized.
[NVIDIA driver persistence guide](https://docs.nvidia.com/deploy/driver-persistence/latest/overview.html)

To measure cold starts deliberately, start each capture from the same known
idle, uninitialized state and use `--gpu-state cold`. Use separate `--only cold`,
`--only smi` or `--only vulkan` captures with `--reps 1` if every sample must
be the first open. Earlier tests and repetitions can warm the GPU. Record the
procedure in the field report. Cold tool captures defer CUDA identification
until after timing. For cold `smi` on a multi-GPU host or with
`CUDA_VISIBLE_DEVICES` set, specify `--pci-bdf`. `vulkaninfo --summary`
enumerates devices system-wide.

The run records whether `nvidia-persistenced` was running at the start and
queries persistence mode after timing. If `nvidia-smi` cannot report it, the
tool reads the per-GPU procfs information or records `unknown`. A running
daemon alone does not establish persistence for the selected GPU. Compare
marks startup-sensitive rows when the recorded setup differs, or when
comparing stock with nvdriver with persistence disabled and both startup
states unknown.

Regular runs need no root and leave module management to you. The separate
`module` test times one unload and one reload of the active module. It requires
root and both `--module-cycle` and `--yes`. Use it only in an idle, disposable
GPU guest. Switch between drivers using the installation workflow above.

With `--module-cycle` the run contains only the module test. The tool never
unbinds or resets a GPU. **Reload applies to the whole module.** `--pci-bdf`
only labels the capture. The driver can claim any matching GPU, even one
that was unbound before the test. For example, `nvidia_rs` with `pci_target=*`
can probe every compatible GPU in the guest. The recovery record does not
restrict probing. Before passing `--yes`, exclude every GPU that must stay
unbound from the guest or the driver's existing selector. If you cannot
guarantee that, skip the test.

Inspect the active driver and its users **without running the module test**:

```sh
DRV=nvidia_rs   # or nvidia for a stock run
ls -l "/sys/module/$DRV/drivers/pci:$DRV/"
cat "/sys/module/$DRV/refcnt"
ls -l "/sys/module/$DRV/holders/"
fuser -v /dev/nvidia*
```

Skip the module test if the guest enforces module signatures, lockdown or
Secure Boot. A matching build ID cannot prove the signature is trusted or
even present. The test refuses to unload unless `sig_enforce` reads `N`,
`/sys/kernel/security/lockdown` selects `[none]` and, on EFI guests, the
SecureBoot variable is readable and disabled. Other policy or file errors
can still prevent a reload. Keep a known working module available for recovery.

PCI addresses such as `0000:01:00.0` identify bound devices, even when
`refcnt` is zero. A `kernel mount` entry from `fuser` can be a bind-mounted
device node. Skip the test if you cannot account for every device and user.
Stop the users and prevent new opens or binds in the guest. **Before unbinding,
save and verify a private recovery record** outside the benchmark output. Include
the module name, each bound PCI address, `/sys/module/$DRV/srcversion`, the
complete `/sys/module/$DRV/notes/.note.gnu.build-id` in hex, and the names and
values under `/sys/module/$DRV/parameters`, including empty device selectors.
Keep the record accessible if the guest stops. A timeout, interrupted process
or full disk can leave you without a final report. Pass `--yes` only once
you have this record.

With the devices still bound, check the reload plan as root:

```sh
python3 tools/driver_bench.py check-module "$DRV"
```

Stop if the check fails. It verifies the module identity, loader configuration,
parameters and signature policy without unloading the module. A successful
check cannot guarantee a later reload. The cycle repeats these checks and
also requires no bound devices and a zero reference count.

Unbind the devices individually. If an unbind fails, stop and
recover the devices already unbound. For example, in a guest with just one
GPU at `0000:01:00.0`, as root:

```sh
bdf=0000:01:00.0
echo "$bdf" > "/sys/bus/pci/drivers/$DRV/unbind" &&
    python3 tools/driver_bench.py run --module-cycle --yes --expect-module "$DRV" --pci-bdf "$bdf" --out module.json
```

If the test refuses to start before unloading, first confirm the same module
is loaded and each recorded device is still unbound. Bind each such address
back to the same driver (`$DRV` from above):

```sh
echo "$bdf" > "/sys/bus/pci/drivers/$DRV/bind"
```

After a successful reload, a manual recovery or a rebind, compare each
`/sys/bus/pci/devices/ADDRESS/driver` link with the saved bindings. Stop on
any mismatch. A successful module test alone does not establish client access.
For `nvidia_rs`, refresh the bind-mounted `/dev/nvidia*` aliases as root:
an alias can still point to a removed node with the old device number.

```sh
systemctl restart nvdriver-devnodes.service   # or: tools/bind_dev_nodes.sh --bind
```

Skip the alias refresh for `DRV=nvidia`: the stock driver and `nvidia-modprobe`
create the nodes. For either driver, run `nvidia-smi` as the intended client
user and check that it lists every expected GPU before resuming workloads.
Stop if the refresh or the client check fails.

The reload probes the GPU again and normally binds it back.
A second unload in the same run would be
refused, so the test records one cycle whatever `--reps` says. For more
samples, unbind and run again. The CUDA tests need the bound GPU and run in a
separate invocation. The module test is admitted on module-level checks only
(the expected module is loaded and healthy, plus the checks below), not on CUDA
device identification. Pass `--pci-bdf` to record which GPU the capture
belongs to.

Before unloading, the test checks that `modinfo` reports the running module's
`srcversion`. It also requires the GNU build-id note in the image selected by
`modprobe --show-depends` to match `/sys/module/MODULE/notes/.note.gnu.build-id`
byte for byte. This requires `objcopy` and, for compressed modules, `zstd`,
`xz` or `gzip`. A missing tool, unreadable note or mismatch stops the cycle
before `rmmod`. The current parameters under `/sys/module/MODULE/parameters`
must be readable and safe to pass back to `modprobe`. The test passes empty
strings as `name=`. In `nvidia_rs`, `pci_target` defaults to `*` in a normal
build and to the empty string with `NV_RS_PCI_TEST_EDU`. The default for
`ga10x_gsp_rm` is `580`. The test skips values shown as
`(null)` and status-only parameters such as `sriov_reveal_armed`.

The test also asks `modprobe --show-depends MODULE`, a dry run that loads
nothing, what the reload would do, so install patterns, soft dependencies and
aliases resolve the way they will for the reload. It must list an `insmod` of
the target module without any configured options. Even an unset parameter
could otherwise acquire a new value at load time. Options on the target's
`insmod` line stop the unload (`module_params_unverified`). Every other
`insmod` in the plan must name a module whose `/sys/module/NAME/initstate`
already reads `live`. A new dependency could probe GPUs outside the target's
PCI selector, so missing or transitional state stops the cycle
(`module_loader_unverified`). Keep dependencies loaded and module files and
configuration unchanged throughout the test.
If it shows an install command that loads nothing instead, such as
a bring-up block `install nvidia_rs /bin/false` or `install nvidia* /bin/false`
(which still lets `insmod` load the module by hand), neither the reload nor the
printed recovery command could bring the driver back, and the test is refused
as `module_load_blocked`. Any other install command in the plan, also one for a
soft dependency, or a dry run that fails, is refused as
`module_loader_unverified`: the tool does not time a custom install command. In both cases unload and load the module by hand to measure it. A
`blacklist` entry only affects loads by alias and does not change the result.

Before unloading, the test checks the module's PCI driver directory for
bound devices and requires a readable zero use count. A bound device or a
nonzero count gives `module_in_use`. Unreadable state gives `health_check_failed`.
The checks cannot prevent a concurrent bind after inspection. A failed reload is not
retried: a plain `modprobe` would apply only the modprobe.d configuration and
could bind GPUs outside the recorded `pci_target`, so the module is left as the
failed reload left it and the recovery advice below names the parameters.
Keep the module files and configuration unchanged throughout the run.
`modprobe` resolves the name again at reload time, so a concurrent update
after preflight can still load a different build before the postcheck.

The reload runs `modprobe` with the same parameters, so a device restriction
such as `pci_target` is kept instead of silently widened. After a reload that
exits with status zero, the test checks that the module is loaded, that
`srcversion` and the build-id are unchanged, and that the parameters read the
same. A zero exit status from `modprobe` alone is not accepted. A mismatch is
recorded as a failed reload. The module stays loaded then, so no recovery
command is printed for it. If `modprobe` exits nonzero, those checks are
skipped.

If `rmmod` or `modprobe` times out, the kernel may still be processing the
request. The recorded driver state is a snapshot. Wait for the original
operation to finish before attempting recovery. Check which module is loaded,
its `srcversion`, build-id, parameters and PCI bindings before using it.
The private failure record includes `original_srcversion` and `original_build_id_note`
(the complete `/sys/module/MODULE/notes/.note.gnu.build-id` in hex) from before
the unload. The sharing tool removes both fields and the module parameters.
Do not start a second load while the first operation might still be running.

For a completed operation that leaves the module absent, the tool prints a
recovery command if it cannot confirm the module is loaded.
It names the parameters the module had before the cycle, for example
`modprobe nvidia_rs pci_target=0000:01:00.0`, and the capture records them.
Load the module as root with those parameters (or with your `modprobe.d`
configuration if it holds them), then check `/sys/module/MODULE/parameters`
and repeat the binding, device node and client checks above before using the
GPU. A bare `modprobe MODULE` or a reboot applies only the
`modprobe.d` configuration: if a restriction such as `pci_target` was set only
for the running load (for example after installing with `CONFIGURE_MODPROBE=0`),
it is lost and the driver can claim other GPUs.
A failed cycle keeps its unload timing but compares as
partial. Because it runs as root, `--module-cycle` cannot be combined with
`--llm`. Run the LLM test in a separate invocation as a normal user.

## llama.cpp inference

CUDA inference is opt-in for both full and quick runs. Add `--llm` to include
inference, or use `run --only llm` to run inference alone. Allow several
minutes and roughly 2 GB of downloads on the first run. On Linux x86-64
the benchmark fetches llama.cpp b13304, its
CUDA 12.8 runtime libraries, and Qwen2.5-1.5B-Instruct Q4_K_M (Apache-2.0,
1.12 GB). Allow extra disk space for the extracted libraries, any fallback
build and one private copy of the model per worker. The default model is sized for 3 GB and
4 GB cards. The test skips when free GPU memory is below its estimate for
the weights, KV cache and working buffers.

Files are cached in `${XDG_CACHE_HOME:-~/.cache}/nvdriver-bench` or the folder
given by `--cache-dir`. Use a dedicated folder without symlinks or `..` in its
path. Each parent must belong to you or root. A group- or world-writable
parent is allowed only with the sticky bit (as on `/tmp`), so other users
cannot replace your cache after verification. A sticky directory itself
cannot serve as the cache. The tool creates the cache and everything it extracts
or builds owner-only. An existing cache folder that you own is tightened in
place (group/other write removed, with a one-line notice). Extracted llama.cpp
programs and libraries are different: a cached tree is reused only if it is
owned by you and nothing in it is group/other writable. A tree that was
writable by others is deleted and extracted or built again from the verified
download, because removing the write bit does not prove its contents are
unchanged. A tree with entries owned by someone else, a symlinked cache entry,
or a link that leaves the tree is refused. The lock, partial-download and
downloaded files are opened without following symlinks and must be regular
files you own. An archive is extracted from a private copy made while it is
hashed, never by reopening the cache entry after it was verified.
Both inference commands and any CUDA retry use the same private copy of
the model. The recorded digest covers that copy, including all shards for
a local model. The tool attempts to remove the worker's staging directory
after the run. If it warns of a `cleanup_error`, check for leftover `.worker-*`
directories and remove them only after the worker has stopped.
Downloads can resume and are checked against the size
and SHA-256 in [the manifest](../tools/driver_bench_llm.py). The source fallback
archive is pinned by size and SHA-256 too: a mismatch fails the fetch, and a successful
fallback records `verified: true`.
`--offline` (also `--no-download`) uses cached or local files and prints the
manifest URL when a needed file is missing. Copy manually fetched files into
the cache under their manifest names.

Use `--llama-bin DIR` for a local build and `--llm-model PATH` for a local
GGUF. The benchmark reads `LLAMA_MODEL` and `CUDA_LIB_DIR`. It ignores
`LLAMA_BENCH` and `LLAMA_COMPLETION` inherited from other tools. Without
`--llama-bin` it uses the pinned, hash-checked downloads.
Run only a local build you trust:
it is recorded as unverified. Use the same build and GGUF on both drivers.
Model paths with a comma are linked under a comma-free name in a temporary
folder, because `llama-bench` splits `-m` at commas.

On Maxwell (sm_50/52), Pascal (including sm_61) and Volta, use CUDA 12.x.
CUDA 13 dropped offline compilation for architectures below sm_75. If
the pinned binary reports no kernel image for the card, the test skips with
a message unless you also pass `--allow-source-build`. With that opt-in, the
tool runs a local CMake build of the pinned source for that card's compute
capability when it finds a compatible `nvcc`. The build takes several more
minutes and its result is cached in the private cache folder.
`run --list --json` lists both `--allow-source-build` and `--llama-bin` under
`extra_opt_ins` with a question to ask first. For a manual CUDA build, use
`-DGGML_CUDA=ON -DCMAKE_CUDA_ARCHITECTURES="50;52;61;70;75;80;86;89"`,
trimming the list to your card. Use `-DGGML_VULKAN=ON` for a Vulkan build.

`--llm-backend vulkan` uses the pinned Vulkan build and requires the system
Vulkan loader and a GPU ICD. `--llm-backend both` measures both backends
independently. If multiple Vulkan devices have the same name, set
`LLAMA_VULKAN_DEVICE` to the correct device from
`llama-completion --list-devices`. The selected device's PCI address must
match the CUDA device in the model-load diagnostics before the benchmark
accepts rates or a completion digest.

The capture includes the model SHA-256, build and backend, GPU compute
capability, artifact verification status, and the model load time and CUDA
model buffer size where llama.cpp reports them. `pp512` measures processing
a 512-token prompt and `tg128` measures generating 128 tokens. The SHA-256
of a fixed greedy completion checks text agreement. The hash excludes
transcript turn headers and the echoed prompt from `llama-cli` output
files, or the exact end-of-generation suffix from completion stdout. A
remaining answer consisting only of `[end of text]` is invalid; the literal
is preserved as part of other answer text. Older hashes can include the
framing and may differ for identical answers.

Both rate measurements are required. If `llama-bench` returns a `pp512`
rate but omits `tg128`, the capture rejects the response before recording
either rate. When comparing saved captures, a rate present on only one
side has no throughput delta.

The LLM test is an end-to-end indicator, not a driver micro-benchmark.
The default workload uses a pinned third-party llama.cpp build and model.
Compare pp512/tg128 speed and the output hash across drivers. Model load time
(`load_ms`) depends on storage and page cache. The tool reads the model once
before the timed load and records `page_cache_warmup_done`, but it cannot
confirm that the pages stayed cached during that load. The comparison shows
the raw timings and always marks the row **not comparable**. The row is
excluded from improvement and regression counts and rankings.

## Read and share the comparison

The grouped tables show the median and 95th percentile (p95) to three
significant digits, and the ratio B/A.
Bandwidth uses decimal GB/s (1 GB = 1,000,000,000 bytes). Memory sizes
use binary MiB or GiB (1 MiB = 1,048,576 bytes; 1 GiB = 1,024 MiB).
Incomplete rows show the successful/requested sample count when they have a
measurement. JSON retains the original numbers and units. Higher is better
for bandwidth and token rates. Lower is better for latency. A complete,
comparable result is **within noise** if the absolute median difference is
at most 5% of A's median, or if the medians are within a factor of 2 of each
other and the difference is at most the larger median-to-p95 gap. Use
`compare --min-effect PCT` to change the effect floor. The summary counts
unusable comparisons as unavailable and ranks up to five improvements and
regressions by the size of their slowdown or speedup. **Output differs**
means the greedy text hashes differed.

The BAR1 test measures CPU access to device memory mapped through PCIe
DMA-BUF. NVIDIA added discrete-GPU DMA-BUF `mmap` support in CUDA 13.3.
Older drivers can reject attribute 152, and DMA-BUF export support alone
does not establish CPU mapping support. The test reports an unsupported
skip for these configurations.
[CUDA 13.3 feature archive](https://docs.nvidia.com/cuda/cuda-features-archive/#cuda-13-3)

To contribute results, generate local sharing files and review them before
posting. The report command also accepts a single capture. The raw capture
keeps the full kernel release (`uname -r`). The sharing files keep its numeric
release and known distribution suffix parts, such as `-155-generic`, `-pve`,
`.fc41.x86_64` or `-microsoft-standard-WSL2`, and show any other suffix part,
for example a local version naming the machine, as `redacted`. The sharing
files keep only recognized public distribution names and versions with one
to three numeric components (e.g. `24.04`). Custom image names stay local.

```sh
python3 tools/driver_bench.py report stock.json nvdriver.json --out-dir share
python3 tools/driver_bench.py report nvdriver.json --field-report --out-dir share-field-report
```

The field report links to the result from `docs/` by default. Use
`--field-report --result-link ./result.json` when keeping the generated
field report next to the generated JSON file.

For a repository field report under `docs/`, omit `--result-link` and
copy `result.json` to the exact suggested repository path printed by the
tool. If you already generated a local report with `./result.json`, regenerate
it without the override before using it under `docs/`.

The tool never uploads results. Use the Benchmark field of the existing
GPU bring-up issue form, or include the result in a field report PR.
[Contribute benchmark results](../benchmarks/results/README.md) · [Field report guide](FIELD_REPORTS.md)

## For AI agents and scripts

- Read `python3 tools/driver_bench.py --list --json` for the test catalogue.
  Download sizes and timings are estimates for the default test configuration.
- Ask the user before enabling an opt-in or driver-unloading test. Use
  the catalogue’s `ask_user` text and pass `--yes` only with their consent.
  Entries can also list `extra_opt_ins`, such as `--allow-source-build` (compile
  llama.cpp from the pinned source) and `--llama-bin DIR` (run a local build).
  Ask for each one separately and add its flag only if the user agrees.
- Never combine `--module-cycle` with `--llm`. They need separate invocations.
  A `--module-cycle` run contains only the module test and needs the user to
  save the recovery record and unbind all GPUs first; ask the user to do
  that, do not do it for them.
  Use the read-only checks above before any module test.
- The benchmark runs without prompts, including when stdin has no TTY.
  LLM inference requires `--llm` or `--only llm`. A driver unload/reload
  requires `--module-cycle --yes` and root.
- Exit codes are `0` for success, `1` for an error or an unsuccessful capture,
  `2` for invalid CLI usage, and `130` for an interrupted capture.
  A worker can fail after recording samples, for example during the greedy
  completion after measuring token rates. The report keeps those measurements
  as partial. They cannot make a capture pass on their own. An independent
  successful test can still count, and a staging cleanup warning alone does
  not invalidate samples.
- `run` writes the raw capture to `driver-bench.json` unless you pass `--out`.
  `report` writes the scrubbed `result.json` in `--out-dir` (current directory
  by default).
