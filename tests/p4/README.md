# Matched Tesla P4 CUDA guest

The persistent Tesla P4 CUDA worker requires MSI or MSI-X. It preserves the
configured MSI policy, so disabling MSI makes this runtime unavailable. A
shared INTx source cannot be isolated after PCI configuration becomes
inaccessible. This requirement applies to the persistent runtime, while
short-lived diagnostics retain the existing IRQ selection.

The matched run uses the same real NVIDIA userspace with both drivers. The
workloads cover NVIDIA-SMI, two seeded kernels, CUDA smoke, CUDA copies and
libraries, cross-process memory and event IPC, and a single-GPU LLM workload.
Each foreground step runs with a deadline. Both guests report bounded driver
teardown and module removal before the launcher declares success.

Build the CUDA 11.8 Pascal payloads with `tests/p4/build_payloads.sh`. Set
`CUDA_HOME` when the toolkit is outside `/usr/local/cuda`. The build writes the
smoke executable, seeded SM 6.1 cubin, CUDA API suite and LLM executable plus
hashes under `target/p4-acceptance/bin`. Provide those files or reuse their
verified copies. Stage the existing CLI built from
`tests/hardware/native_hello.rs` under `target/p4-validation/guest-share/bin`
alongside NVIDIA-SMI. Stage the standard extracted `gp10x.fw` in
`target/p4-validation/guest-share/firmware` for Devinit. To rebuild it with the
matching stock `libcuda` link library, use
`rustc --edition 2024 -C opt-level=2 -L native=<libcuda-directory>` with that
source and use `-o` to set the staged filename `native-hello`.

Use the 5.15.0-204 guest kernel, base VM filesystem, QEMU/SeaBIOS, stock
580.178.04 modules and userspace, and CUDA 11.8 libraries at the paths in
`build_matched_guest.sh`. On the Rust side, stage the forced-IBT-audited modules
`nvidia_rs.ko` and `nvidia_rs_dma_retention.ko` of one build in
`target/p4-acceptance/guest/modules` and create
`target/p4-acceptance/guest/rust-module.sha256` with `sha256sum` of both from
the repo root.

The end-to-end build and launch commands below require the companion guest init
(`tests/p4/matched_guest_init.sh`, PR `#3293`) and launcher
(`tests/p4/run_matched_guest.sh`, PR `#3466`) scripts to be present alongside
`tests/p4/build_matched_guest.sh` (or pass `P4_INIT_SCRIPT` when testing the
builder standalone).

```bash
export P4_GUEST_DIR="$PWD/target/p4-acceptance/guest/cuda-candidate"
tests/p4/build_matched_guest.sh
tests/p4/run_matched_guest.sh cuda-preflight-stock
tests/p4/run_matched_guest.sh cuda-preflight-rust
```

The preflights attach no GPU and check the shared-memory and child-execution
prerequisites plus loader dependencies. After the repository validation gates
and host health checks pass, use the same endpoint already bound to `vfio-pci`
for both runs. Check the stock exit and teardown before starting Rust.

```bash
tests/p4/run_matched_guest.sh cuda-stock "$P4_BDF"
tests/p4/run_matched_guest.sh cuda-rust "$P4_BDF"
python3 tests/p4/compare_cuda_guest.py <stock-log> <rust-log>
```

The comparator requires valid completion markers and the same input manifest.
It compares deterministic workload outputs and reports memory capacity from
NVML, CUDA runtime and CUDA driver queries separately. Any capacity discrepancy
sets `full_match` to false. A workload difference or invalid evidence exits
unsuccessfully. The LLM workload uses a single GPU with no cross-GPU links.
