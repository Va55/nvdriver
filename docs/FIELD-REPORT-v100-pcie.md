# Field report: Tesla V100-PCIE-16GB in a VFIO guest, kernel 6.12.121+deb13-amd64 — kill-stress, two-card BAR assignment, and fault-handling regression evidence

Status: **working** on `master` `665d159fc`. Written 2026-12-30. Everything below was
measured on the configuration described; nothing is extrapolated from another host.

Host identifiers are redacted (host names, addresses, serial numbers, raw log paths).

## Environment

- **GPU:** Tesla V100-PCIE-16GB — **PCIe form factor, not SXM2** — in a disposable VFIO
  guest. A second, identical run configuration used **two** V100-PCIE-16GB behind a PCIe
  switch (x3130-class).
- **Guest kernel:** `6.12.121+deb13-amd64`. **Host user libraries:** `580.178.04`. The
  two-card configuration runs with 24 GiB guest RAM.
- **nvdriver:** built from `master` `665d159fc`. Module params:
  `uvm_sysfs_compat=1 runtime_engines=1 v100_hbm_ndiv=0 driver_version=580.178.04`.

## Kill-stress: 0 faults of 7 (the #2089 scenario)

UVM managed-memory teardown under SIGKILL. The child process runs an endless kernel storing
to its allocation; it is SIGKILLed after 6 s; a fresh process 3 s later creates a context,
launches a kernel and checks 256 words.

Seven kills total:

| Arm | Kills | SIGKILL-to-settled |
|---|---|---|
| managed | 4 | 1.10 / 1.11 / 1.08 / 1.08 s |
| device | 2 | 1.09 / 1.10 s |
| idle | 1 | 0.03 s |

Result: **0 faults — no Xid of any kind, 0 wrong words, every new context came up clean.
fails=0 of 7.**

## Two-card BAR assignment: 39-bit failed and 40-bit succeeded in this configuration (#5085 scenario)

Two V100-PCIE-16GB behind an x3130-class PCIe switch:

- At a **39-bit** guest physical width the 64-bit PCI window does not fit and both 16 GiB
  BARs come up `failed to assign`; `cuInit` returns 101.
- At **40 bits** both cards are assigned, CUDA parity exits 0, and peer-to-peer copies are
  exact in both directions: 4.34 / 4.65 GB/s, ring 4.68 GB/s.

One run each. That establishes 40 bits works and 39 bits did not in this configuration
(two V100-PCIE-16GB, 24 GiB guest RAM, x3130-class switch); it does not establish that
every 39-bit host fails or that 40 bits is the minimum everywhere. The floor in #5085 is
a conservative contract derived from these measurements, not a universal law.

## Fault-handling regression evidence (#4964 scenario)

Plain `master` `665d159fc` **without** that change failed the `uvm_replayable_fault_test`
suite on the V100: **Xid 31 with `mapped=0`** — a fault at an address UVM had no mapping for.

## Limits

- Single session, single card for most runs; the two-card results are one run each.
- PCIe form factor, not SXM2.
- No stock `580.178.04` kernel-driver run in the same session for side-by-side comparison
  (user libraries only).
- Host names, addresses, serial numbers and raw log paths are deliberately omitted.

## Related issues

#2089 (kill-stress / UVM managed-memory teardown), #5085 (two-card BAR assignment),
#4964 (fault-handling regression, the Xid-31 evidence above).