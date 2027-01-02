# Summary (what’s this all about?)

A little over a month ago, my Tesla V100-SXM2-16GB suddenly started throwing
up the errors below during an LLM inference run. To put it mildly, the card
was unusable. This patch, which disables data bus inversion (DBI) on the
V100’s HBM2 memory, is a by-product of our investigation. It never occurred
to me at the outset that we’d end up having to write such a patch.

It’s a fairly unusual fault, so I thought I’d put down how we arrived at a
likely cause and include the account with the patch. I hope it’s of some use
to someone.

```text
Nov 22 07:02:34 <host> kernel: NVRM: Xid (PCI:0000:61:00): 48, An uncorrectable double bit error (DBE) has been detected on GPU in the framebuffer at physAddr 0x3cb664e80 partition 3, subpartition 1.
Nov 22 07:02:34 <host> kernel: NVRM: Xid (PCI:0000:61:00): 171, HBM, Uncorrectable DRAM error in FBPA 3 subpartition 1 physAddr 0x3cb664e80
Nov 22 07:02:34 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000003cb664).
Nov 22 07:02:34 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000003cb664).
[...]
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 48, An uncorrectable double bit error (DBE) has been detected on GPU in the framebuffer at physAddr 0x11086b20 partition 3, subpartition 1.
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 171, HBM, Uncorrectable DRAM error in FBPA 3 subpartition 1 physAddr 0x11086b20
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000003cb664).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x0000000000000007).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000003655de).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000001cf369).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000000d94c2).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000000d7caa).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000000d4050).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000000ac707).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x00000000000a76df).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x000000000009bb07).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x0000000000013348).
Nov 22 07:15:39 <host> kernel: NVRM: Xid (PCI:0000:61:00): 64, Dynamic Page Retirement: Fatal Error, unable to retire page (0x0000000000011086).
```

# Why did that fix it?

The ECC errors appear to have been caused by a fault somewhere in the HBM2
DBI circuitry. They stopped altogether when we disabled DBI, so I’m fairly
confident we’ve got that right. Disabling DBI may increase power consumption
slightly.

# What made us suspect DBI?

1. We found that we could transfer data between the same two physical
   addresses and sometimes get double-bit errors (DBEs), sometimes none.

- Test set-up

| Parameter | Value |
|---|---|
| Source address | 3fcaed000 |
| Destination address | 3faf37000 |
| Transfer size per step | 1 KiB |

- Results

| Test mode | How the source data was prepared | DBEs | Mismatched bits |
|---|---|---|---|
| CUDA A | FECS | 173 | Not measured |
| CUDA B | FECS | 162 | Not measured |
| Mode 2 | CPU-generated pattern | 0 | 0 |
| Mode 3 | FECS | 116 | **0** |
| Mode 4 | Golden context written back by the CPU | **0** | **0** |
| Mode 5 | As above, with an extra transfer to try to evict the data from the cache | **38** | **304** |

2. In mode 5, the figures worked out at eight flipped bits per affected
   word. We wondered whether the distribution of those bits might tell us
   something about the nature of the fault. We repeated the transfer twice
   under the same conditions as in mode 5, recording which bits flipped and
   whether they flipped in the same places on both runs.

| Measurement | First run | Second run |
|---|---:|---:|
| DBE | 39 | 38 |
| Mismatched words | 39 | 38 |
| Flipped bits | 312 | 304 |
| Bit positions | 56–63 | 56–63 |
| 1→0 | 101 | 101 |
| 0→1 | 211 | 203 |
| Pages affected | 7 | 7 |

3. Seeing the same eight bit positions come up each time gave us an inkling
   that DBI might be involved. We decided to try a few specific data
   patterns.

| Input | Affected 1 KiB steps | Incorrect 64-bit words | DBEs on 3/1 |
|---|---:|---:|---:|
| All 00 | 0 | 0 | 0 |
| All FF | 34 | 2,176 | 2,176 |
| SplitMix64 | 34 | 1,097 | 1,097 |
| All AA | 5 | 203 | 203 |
| All 55 | 7 | 266 | 266 |
| Alternating all-zero and all-one words | 34 | 1,088 | 1,088 |
| Alternating 00/FF in byte 3 only | 34 | 1,088 | 1,088 |
| Alternating 00/FF in byte 7 only | 0 | 0 | 0 |

Byte 0 is the least significant byte. The table uses full counters.
Detailed logging stopped at 512 mismatches per run, so we could not
inspect every individual mask in the larger runs.

The last two rows were the surprise. Changing byte 3 alone could flip
byte 7. One recorded example was `0x00000000ff000000` becoming
`0xff000000ff000000`. Changing byte 7 alone passed. A list built from the
golden context would miss many locations exposed by all ones. We started
looking for a shared inversion control signal. We cannot identify a
specific physical pin from the logical byte number.

# Finding the registers that disable DBI

We compared the board's VBIOS initialization tables with live register
reads. The candidate for HBM mode register 0 was `0x9a0300`, initially
`3`. We used the existing PMU sequencer to pause traffic around the change.
Each trial started from a reboot.

1. **Rewrite 3 as a control.** All 34 affected steps matched the no-write
   run, including each counter delta and raw error register pair.
2. **Write 0 and wait.** Readback confirmed zero. A 16 MiB scratch copy
   produced four errors on 9/0 before the payload test began. The decoded
   candidate lay in the final MiB of the scratch source. Copying only the
   first 15 MiB let us continue. The reason for that difference is open.
3. **Read the source directly.** With the candidate already zero, all
   140,032 all-one words read correctly before scratch traffic. Afterwards
   every word read as zero, even without a payload CE copy. ECC stayed
   quiet. A mixed test also produced errors across all 32 subpartitions
   for some inputs. We had introduced a much wider problem.
4. **Test nearby controls.** Changing `0x9a0394` from `0x2098` to either
   `0x2080` or `0x3cc0` alongside the zero write left the fixed-pattern
   failures unchanged.
5. **Pair the zero write with a second one at `0x9a0594`.** Its initial
   value was `0x101`. On two boots all eight patterns passed before and
   after the 15 MiB scratch copy, with no observed ECC increase. Each
   pass checked 17,504 words per pattern, including pseudorandom data.

The paired result fits a mismatch between the two ends of a DBI link.
Register readback alone cannot establish which end changed. We did not
test `0x9a0594` alone or determine the individual roles of bits 0 and 8.

## Trying the patch

**Experimental. Use an isolated test machine with a recovery path.**
Changing live memory settings can hang the GPU or silently corrupt data.
Keep ECC enabled. The driver has no automatic rollback. Reboot after
testing, including after a failed attempt.

The [workaround](STOCK_DIVERGENCES.md#sd-5459-experimental-v100-dbi-workaround-for-a-single-pci-device)
defaults to off. It matches PCI ID `10de:1db1`, subsystem `10de:1212` and
one exact PCI address. Check both IDs with `lspci -Dnnv`. A nonmatching
device skips the workaround. With the patched module built and the target
free of other drivers, substitute your own full PCI address below.

```sh
bdf=0000:61:00.0
# nvidia_rs.ko needs the helper module first, and insmod resolves no dependencies.
# If a helper from an earlier build is loaded, its GNU build-id must match this build.
if [ -d /sys/module/nvidia_rs_dma_retention ]; then
  note_dir=$(mktemp -d) || exit 1
  objcopy -O binary --only-section=.note.gnu.build-id ./kernel-open/nvidia_rs_dma_retention.ko "$note_dir/dma_retention.note" &&
    sudo cmp -s "$note_dir/dma_retention.note" /sys/module/nvidia_rs_dma_retention/notes/.note.gnu.build-id
  note_status=$?
  rm -rf "$note_dir"
  [ "$note_status" -eq 0 ] || { echo "helper build-id differs or cannot be read: stop" >&2; exit 1; }
else
  sudo insmod ./kernel-open/nvidia_rs_dma_retention.ko
fi
sudo insmod ./kernel-open/nvidia_rs.ko \
    runtime_engines=1 uvm_sysfs_compat=1 \
    pci_target="$bdf" v100_disable_dbi="$bdf" v100_hbm_ndiv=0
```

Keep the effective NDIV at zero when starting the runtime. Once running,
the selected card ignores live NDIV overrides and logs a warning for a
non-zero request. Other cards still honour their own map entries or the
global setting. Clear the override before restarting the selected card.

Follow the usual nvdriver bridge and device-node setup. The first device
open, for example by `nvidia-smi`, triggers the trial. Check the kernel log.

```sh
sudo dmesg | grep -iE '444249|Xid|DBE|HBM2'
```

| Bringup note | Meaning |
|---|---|
| `44424900 00000001` | About to submit the sequence |
| `44424901 00000001` | Readbacks and ECC checks passed |
| `444249ff` | Failure. The next word identifies the stage or register |

Require the success note for the target device. The
[driver](../src/nvidia/kernel/pmu_bringup.rs) checks the board configuration
and ECC state, then uses the [22-word sequence](../src/nvidia/src/gpu/hbm_precharge.rs)
at most once per module load. It writes zero to `0x9a0300`, waits 1,000 PTIMER
units, writes zero to `0x9a0594`, waits another 1,000 units and resumes
traffic. It checks that `0x9a0390` and `0x9a0394` retain their expected
values.

Opening a client on an already running GPU does not repeat initialisation.
If the runtime starts again during the same module load after a successful
trial, the driver checks the board, the zero settings and ECC again without
resubmitting the script. A reset that restored the original values will fail
this check. After a failed trial or failed recheck, reboot before trying
again. Later starts are refused before HBM clock setup.

The experimental pattern generators and tracing tools are absent
from the patch.

## Back to the original test

We removed the experimental WPR relocation, page exclusion and transfer
splitting. The same CUDA binary and seed passed again, including context
destruction. This time the volatile uncorrectable count stayed at zero
and the kernel log showed no Xid. Strata inference also ran without
reported errors. The earlier experimental build had handled about 60
light requests.

We have yet to verify sustained load, the full memory capacity or a second
board. For another card, compare known data after substantial memory traffic
and check ECC independently. The most useful lesson from this board was
how easily either check could pass on its own.
