# Contributing to `nvdriver`

Thank you for contributing to `nvdriver` (`nvidia_rs.ko`)! This guide outlines our engineering standards so pull requests stay clean, verifiable, and safe to merge.

## Core Principles

1. **Clean-Room MIT Implementation:** Never copy proprietary NVIDIA source code or machine code into the repository. Derive exact algorithms, register sequences, struct layouts, and error-status ordering through static reverse engineering (REA) of NVIDIA `580.178.04` (and `620.x` where applicable), then implement them cleanly in `#![no_std]` Rust.
2. **Exact-Logic Parity (No Guessing or Stubs):** Before modifying RM controls, class constructors/destructors, UVM ioctls, MMU page-table formats, FIFO/runlist/CCSR logic, or GSP-RM boot sequences, verify exact field offsets, bitmasks, status codes, and hardware register sequences against the original driver.
3. **No Artificial Restrictions:** Match hardware behavior faithfully, but do not reproduce NVIDIA's software-only product-tier, brand, virtualization, or chipset lockouts (see [docs/PARITY_AND_UNLOCKS.md](docs/PARITY_AND_UNLOCKS.md)).
4. **Keep C Minimal & Stateless:** New tables, refcounting, and lifecycle state machines belong in `#![no_std]` Rust (`src/nvidia/src/` and `src/nvidia/kernel/`). Keep C in `kernel-open/` limited to thin Linux kernel header wrappers (see #142).
5. **Keep Evidence Categories Separate:** In commit messages, PR descriptions, and comments, distinguish static analysis/emulation (`[A]`/`[D]`/`[E]`), observed stock behavior (`[T]`/`[O]`), software QEMU EDU guest tests, and live physical silicon runs. Never claim physical-silicon verification that was not actually run.

## Future-generation GPU architecture

Start with [hardware onboarding](docs/COMPOSABLE_HARDWARE_ONBOARDING.md),
the [integration plan](docs/GENERATION_INTEGRATION_PLAN.md) and the
[generated contributor map](docs/GENERATION_CONTRIBUTOR_MAP.md).

Extend shared selectors and versioned capability contracts instead of copying
a generation's entire implementation. Identify the exact device, firmware and
resource dependencies; implement only the verified deltas. Record unknowns
explicitly, preserve older-device regressions and do not enable a new device
without the [qualification evidence](docs/COMPOSABLE_HARDWARE_QUALIFICATION.md).

When changing a mapped source, review its linked guidance. Check the map;
regenerate it only when the domain definitions or guidance change:

```sh
python3 tools/generate_generation_guide.py
python3 tools/generate_generation_guide.py --check
```

The structural check detects missing or unmapped paths within the declared
composable-hardware namespaces, not changes to file contents or stale explanations. The PR author
must describe the architectural impact and update the human-authored guides
where behavior or onboarding changes; otherwise explain why no guide change
is required. Maintainers should route review to the relevant domain role in
the map; these roles do not designate named owners, and any contributor with relevant
evidence and expertise may review any domain. To block merges when the map
check fails, maintainers can require the `generation-docs` status check
from the **Future-generation documentation** workflow.

## Strict Kernel-Module Hygiene Rules

`nvidia_rs.ko` links `#![no_std]` Rust directly into a Linux kernel module and enforces strict static checks via `tools/check_kernel_module.py`:

- **Zero** `R_X86_64_GOTPCREL` / unsupported GOT relocations
- **Zero** compiler-emitted calls to `memcpy`, `memset`, `memmove`, or `strlen`
- **Zero** SIMD / x87 instructions (x86_64) or NEON/FP instructions (ARM64)
- **Zero** unwind tables (`.eh_frame`, `.gcc_except_table`)
- Every function stack frame **<= 1,024 bytes** (`#[inline(never)]` + heap workspace for large buffers)
- Mitigation clean under `CONFIG_MITIGATION_RETHUNK`, `CONFIG_MITIGATION_SLS`, `CONFIG_X86_KERNEL_IBT`, and `CONFIG_CALL_PADDING`

## Local Validation Gate

Before opening a pull request, run the offline build and test commands (these do not require `sudo` or load any kernel module):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
make modules
make -C src/nvidia audit-codegen
python3 tools/check_native_codegen.py
NV_RS_KERNEL_IBT=1 python3 -m unittest tests/kernel-module-gate/test_gate_cases.py
python3 tests/kernel-module-gate/test_kernel_archive.py
```

On a dedicated/disposable test machine where loading experimental kernel modules is acceptable, you can run the full validation suite including live `sudo insmod`/`rmmod` of `nvidia_rs.ko` and `/dev/nvidia-rsctl` smoke tests:

```sh
sh tools/validate_all.sh
```

For a validation failure, start with the current invocation's `FAIL <step>`
line. Step logs are under `target/validate-logs/` and use the exact step
name: `modules` writes `modules.log`, and `generation_readiness` writes
`generation_readiness.log`. `times.txt` records step timings. A run that
stops early can leave logs from an earlier invocation in that directory.

When modifying kernel C adapters (`kernel-open/`), DMA/IOMMU paths, or PCI/owner lifecycle code, also run the software QEMU EDU guest tests (no physical GPU required):

```sh
sh tools/vm/build_guest_test.sh
sh tools/vm/build_initramfs.sh
python3 tools/vm/run_guest.py
python3 tools/vm/run_guest.py --iommu
```

### Refreshing the parity ledger

Use the CUDA and NVML libraries from NVIDIA's
[Linux x86-64 580.178.04 installer](https://download.nvidia.com/XFree86/Linux-x86_64/580.178.04/).
Extract `libcuda.so.580.178.04` and `libnvidia-ml.so.580.178.04` alongside
the stock modules in `target/stock-580-kmods` or `NV_RS_STOCK_KMODS_DIR`.
Use `NV_RS_LIBCUDA` and `NV_RS_LIBNVML` for other paths to those same
files. Both libraries are verified by SHA-256.

Run `python3 tools/build_parity_ledger.py --strict --check` after rebasing,
before a full validation run. For an intentional inventory change, run the
same command without `--check` and review the generated JSON and Markdown
in the same patch. If it also fails on clean `master` with the same inputs,
refresh the upstream ledger separately. When stock modules are available,
`tools/validate_all.sh` runs this check first and stops on failure.

The combined check prints a success message and a summary to stdout on
exit 0. Missing required inputs or a pinned library digest mismatch exit
2, failed strict checks exit 3, and missing or out-of-date generated
reports exit 4. These diagnostics go to stderr.

To see what a regenerated ledger actually changes, compare the two JSON files
with `python3 tools/build_parity_ledger.py --semantic-diff OLD.json NEW.json`.
It needs no stock inputs and prints the comparison as JSON to stdout.
Identical reports and source-line-only moves (`location_drift`) exit 0.
Added or removed rows and changes to status, verification, evidence, or
finding notes are semantic changes (exit 5). Unreadable inputs or inputs
that fail ledger shape validation produce a diagnostic on stderr and
exit 2 without a comparison. Rows of one file
that share a masked id (several loops in that file) cannot be matched to one
loop from the ledger; a line-only change among them is reported as
`uncertain_correspondence` (`uncertain`, exit 6), not as drift.

## Hardware Testing Safety

- Prefer disposable VFIO QEMU/KVM VMs (`sudo python3 tools/vm/run_vfio_guest.py --bdf <bdf> --driver rust`) over bare-metal testing whenever IOMMU isolation is available.
- Never issue a sysfs PCI reset (`.../reset`) on a GPU bound to stock `nvidia.ko`, and never run `mmiotrace` across workloads on stock `nvidia.ko`.
- Check `dmesg` and clean module unload (`rmmod nvidia_rs`) after hardware runs, and report exact commit SHA, kernel version, GPU PCI ID, and logs in your issue or PR.

## Pull Request Guidelines

`nvdriver` is a fast-moving, pre-1.0 open-source project optimizing for high velocity alongside strict correctness. `master` is protected against direct pushes and requires green CI (`build-gate`) before merging.

- **One issue or subsystem per PR:** Keep PRs small and single-topic—avoid bundling unrelated fixes into a single PR so reviews, rebases against active `master`, and `git bisect` stay fast and conflict-free.
- **All changes via PR + CI:** Direct pushes to `master` are disabled; every PR must pass `build-gate` and automated review before merging.
- **Stay in sync with `master`:** Fetch and rebase on `origin/master` before pushing.
- **Add unit tests:** Every bug fix or new subsystem behavior should include host unit tests (`cargo test` or `tests/` Python tests) that fail without the fix and pass with it.
- **Kernel compatibility:** Read [docs/KERNEL_COMPAT.md](docs/KERNEL_COMPAT.md) before adding any Linux kernel version guard.

## Sign-off (DCO)

We recommend signing off every commit: `git commit -s` adds a `Signed-off-by:` line with your name and email, saying you wrote the change or have the right to submit it under the project license. No sign-off check blocks a PR today.

- Add it to commits you already made: `git rebase --signoff origin/master`, then `git push --force-with-lease` to **your own** branch.
- An AI agent never signs off for itself. The person who directed the agent signs off with their own identity. Human `Co-authored-by:` trailers are optional and do not replace the sign-off.

## Your first pull request

GitHub may hold the first workflow run of a first-time contributor until a maintainer approves it, so `build-gate` can show as pending or missing for a while. This is not a rejection. Maintainers also look more closely at changes to `.github/`, `install.sh`, `dkms.conf`, `packaging/` and the scripts in `tools/`, because these run on other people's machines or in CI.

## Triage, labels and drafts

- Pull requests get `size/XS`..`size/XL` and `area/*` labels automatically after the Build gate has run. Changed lines in `reports/`, `captures/`, `analysis/`, `licenses/`, `HANDOFF.md`, `Cargo.lock` and `*.bin` files are not counted.
- A maintainer may ask you to split a large PR (one topic per PR) or point out that another open PR touches the same files (`duplicate-candidate`). That is a question, not a verdict.
- Open a PR as **Draft** while it is work in progress. Mark it ready when `build-gate` is green and you want a review.
- **Soft WIP cap (#4365):** Keep at most **20** open non-draft PRs per contributor or automated pipeline at a time. Queue additional changes locally (or in Draft PRs) until existing PRs merge, and batch small related docs or cleanup edits so shared CI runners and review quotas stay responsive for everyone.
- Nothing closes pull requests automatically at the moment.

## Run the gate locally

The `Build gate` workflow runs these; run them before you push. The offline
Python suite supports Python 3.10, but on that version it skips tests that
launch the VBIOS corpus parsers: their process-group support requires
Python 3.11 or newer.
Use Python 3.12 to match CI.

`make check` also needs the host assembler and ELF tools from `binutils`:
the kernel-module checker fixtures invoke tools such as `as` and `objdump`
even when you are not building the driver module.

```sh
make check                                           # cargo fmt, clippy, lib tests and generated-file checks
make modules KERNEL_OUTPUT=/path/to/kernel/headers   # builds nvidia_rs.ko; needs Linux kernel headers
pip install -r requirements-ci.txt                   # pinned ruff, actionlint and pyyaml
python3 -m unittest discover -s tests/offline
SHELLCHECK_OPTS='-e SC2012' actionlint               # same shellcheck option as CI
python3 tools/check_workflow_policy.py               # policy checks for .yml and .yaml workflows
```

CI also runs the `ruff` error subset below (the `lint` job in `.github/workflows/build.yml` is the authority for the exclusion list; the 12 `tools/` files in it still fail on master and are a baseline):

```sh
ruff check --select E9,F63,F7,F82 \
  --extend-exclude reports \
  --extend-exclude analysis \
  --extend-exclude tools/check_gpu_acr_construct_binary.py \
  --extend-exclude tools/check_gpu_acr_load_binary.py \
  --extend-exclude tools/check_gpu_acr_unload_binary.py \
  --extend-exclude tools/check_gpu_bar1_setup_binary.py \
  --extend-exclude tools/check_gpu_falcon_ls_start_binary.py \
  --extend-exclude tools/check_gpu_falcon_vaspace_binary.py \
  --extend-exclude tools/check_gpu_pmu_fbq_binary.py \
  --extend-exclude tools/check_gpu_pmu_level_binary.py \
  --extend-exclude tools/check_gpu_pmu_ls_start_binary.py \
  --extend-exclude tools/check_gpu_pmu_service_binary.py \
  --extend-exclude tools/check_gpu_pmu_unbind_binary.py \
  --extend-exclude tools/pmu_original_environment.py
```

**Do not run `tools/validate_all.sh` on a shared or personal machine.** It has a live step (`sudo -n python3 tools/run_live_control.py`) that runs `insmod` on `nvidia_rs.ko` and opens `/dev/nvidia-rsctl`; `--offline` or `NV_RS_SKIP_LIVE=1` skips it. Run it live only on a dedicated test machine, as described in [Local Validation Gate](#local-validation-gate).

## Commit attribution

Use a human commit author. Human `Co-authored-by:` trailers are welcome, but do not attribute authorship to AI tools or vendors in commits or PR titles and descriptions. Human sign-offs remain separate from co-author trailers. The `attribution-policy` check inspects every PR commit and the PR title and body; maintainers must also review any manually edited merge message.

The workflow reads the attribution rules from the event base commit (or merge-group base); when the base has no policy yet, it uses the introducing workflow’s rules. For PRs it checks the union of commits from two immutable comparisons against the event head, using the event base and the synthetic merge commit’s base parent. A normal `pull_request` workflow is itself PR-controlled: this check is not tamper-proof until an administrator requires a trusted workflow from a protected source with suitable rules that contributors cannot bypass. A required check name alone or an existing PR-controlled gate is not sufficient.

After rollout, each already-open PR needs a new supported `pull_request` event (for example,
`synchronize` or `reopened`). Re-running an old workflow run does not count. The merge-queue
`merge_group` check only inspects commits. Before queueing or merging, require a successful
`pull_request` run for the current PR head, title and description. Review manually edited
merge messages separately.
