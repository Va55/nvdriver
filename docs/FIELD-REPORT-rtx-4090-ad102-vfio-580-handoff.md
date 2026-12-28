# RTX 4090 under VFIO with R580 after a stock session and after a guest reboot

On the same physical AD102, the first NVDRIVER CUDA job failed after a stock CUDA session.
It passed after a guest reboot when NVDRIVER ran the first workload. Both runs used the
same module, firmware files, guest PCI function and executable. WPR2 was clear at entry
in both runs. A clear WPR2 high register alone did not predict a successful handoff.

## Physical setup and scope

The RTX 4090 (`10de:2684`) and a Quadro RTX 6000 (`10de:1e30`) each had a dedicated
single-GPU passthrough guest. Both guests ran `6.12.122+deb13-cloud-amd64`. The GPU was
at `0000:01:00.0` inside each guest and was not the guest boot display. No host reboot
or manual PCI reset intervened between the two AD102 trials.

The local integration tree `e53f44813c8f4e69ec860803f074e3107e94e03a` was based on
`f6c0ff23eb89a6454857d3f936b3debdb9f63e00` with the changes from #3755, #3760, #3761
and #3764 in that order. This includes the UUID change from the closed #3755.
The module SHA-256 was `00cd405ebf851cc30e9f64f4d8edb8be2071f1c56ab6169a84402e00972f7e8c`.

Each trial began with a separate diagnostic load with `hardware_inventory=1`,
`bringup=0` and `runtime_engines=0`. One open returned the expected `EOPNOTSUPP`.
All 107 inventory offsets appeared in order, followed by the family note and stage 1.
PMC_BOOT_42 was `192a1000` on AD102 and `162a1000` on TU102. Some engine registers
returned `0xbadf…` values in this pre-initialization snapshot.

The runtime load used `runtime_engines=1 ga10x_gsp=1 ga10x_gsp_rm=580 driver_version=580.178.04 uvm_sysfs_compat=1`.
Both loads targeted the single PCI function with `enable_resizable_bar=0 nvlink=0`.
The four AD102 boot files were staged privately and supplied via a temporary firmware
search path. The installed `gsp_ga10x.bin` SHA-256 was
`3b89a63f2e7a0b496113d6e727564e902456fd81017b21d35d3eaba76b24dab2`.

Each CUDA trial ran one process with a 15-second limit using the PCI-selecting
`tools/adds-bench/cuda_wait` from #3760, with arguments `stream 8 sparse 20 0000:01:00.0`.
A pass required the expected device and 160 unique sample/waiter pairs, each with
`correct=1`. The executable SHA-256 was
`65f6236787f5b98f0972194691ea21abdac713830e163ad36cd7e23f2d2f2013`.

## Results

| Physical GPU and preceding state | GSP initialization result | CUDA output |
| --- | --- | --- |
| AD102 after stock CUDA and persistence, then stopping the daemon and unloading stock | `0x40` after 485 ms | Device lookup failed, zero samples |
| Same AD102 after restarting the guest, before any stock workload or persistence daemon | `0` after 820 ms | 160/160 correct |
| TU102 in a separate guest with idle stock modules removed | `0` after 825 ms | 160/160 correct |

The stock modules loaded at boot in the restarted guest. Before the swap, the stock
module had zero references and there were no NVIDIA device nodes. This was a guest
reboot, not a power cycle. No second NVDRIVER workload or runtime unload was attempted
after either success.

## How to read the failure

Both AD102 logs show successful FWSEC-FRTS and Booter Load mailbox results. The driver
prints the words `GSP-RM up` before checking the initialization event status. The
first two numbers following `result` are elapsed milliseconds and status, both in hex.
The failed trial logged `1e5 40`, followed by `GSP_INIT_DONE reported an error`.
Status `0x40` is `NV_ERR_INVALID_STATE`. Booter Unload then returned mailbox values
`88 ff`, WPR2 remained up, and the driver quarantined 13 DMA allocations and the GSP
slot. The guest remained reachable. There was no Xid or kernel oops in the capture.

In the passing trial, the Ada scrubber logged completion and the sequencer logged
activity before `334 0`. Neither diagnostic appeared in the failing trial. Apart from
the two timer words, the only inventory differences were at FECS and GPCCS offsets
`409100`, `409240`, `41a100` and `41a240`. All four returned `badf1201` after the
stock workload and the pairs returned `00000010`, `00003000` after restart.

These observations give a working test order for this guest. They do not establish
which state survived the stock session, whether the scrubber decision caused the
failure, or whether a live driver handoff is reliable. Preserve the failure log and
stop on quarantine. This comparison gives no basis for forcing the scrubber or
disabling the WPR2 guard.
