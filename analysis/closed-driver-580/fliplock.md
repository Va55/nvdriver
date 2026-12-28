# NVKMS 580.178.04: SET_FLIPLOCK_GROUP (SD-15)

## Static evidence

The installer and closed modeset object match the [pinned hashes](../../reports/display-parity/crc-contract.md).
REA inspected the linked x86-64 `nvidia-modeset.ko` with SHA-256
`f4252f8c7718dafa4ad20c3d283a38a05fe5f380ab0e6f4b3eb811d2b53f5c82`.
Offsets below are section-relative for this build. Resolve ELF relocations before
following calls. Open 580 `nvkms.c:4753–4840` and `nvkms-evo.c:2444–2769`
provide names for the observed checks.

### Dispatch and serialization

`nvkms_unlocked_ioctl` (`.text+0x720`) rejects an absent file context
(`-EINVAL`), wrong ioctl number or encoded size (`-ENOTTY`) and failed 16-byte
outer copy (`-EFAULT`) before locking. It retries the PM read lock
(`nvkms_pm_lock`, `.bss+0x1e0`) with signal checks (`-EINTR`), then acquires
`nvkms_lock` (`.bss+0x220`) interruptibly. Acquisition errors propagate.
It rechecks the context, calls `nvKmsIoctl`, releases the semaphore and then
the PM lock. At `0x839`, `cmp $1,%bl; sbb %rbx,%rbx` converts false to
`-1` (`-EPERM`) and true to zero. A context lost under lock also returns `-1`.
The KAPI callers at `0x2080` and `0x2130` do not go through this errno conversion.

`nvKmsIoctl` (`0x7ad0`) selects a 72-byte descriptor. Slot 60 is
`_nv002458kms + 0x10e0` (`.rodata+0x273a0`), relocated to `_nv000779kms`.
Size must equal 328. The userspace path allocates a zeroed buffer, copies
324 bytes in at offset 0, calls the handler and attempts a four-byte copy
out at offset 324 even on handler rejection. Allocation or inner copy
failure returns false. The handler never writes the reply. Slot 59 is
NOTIFY_VBLANK (20 bytes); the old single-head ID table from #694 cannot
represent this ABI. The 620 command 58 layout is separate.

### Validation and lifetime

1. `_nv000779kms` (`0x2f30`) walks up to eight 40-byte records after the
   four-byte prefix. The first zero display mask terminates the list. An
   empty list fails. Per record: handle +0, display mask +4, eight head
   masks +8. `_nv002828kms` (`0x6b6d0`) indexes the per-open table at +0x50
   with a nonzero, bounded, one-based handle.
2. Require the open-device flag at +0xe50 or identity with either owner
   pointer at device +0x270/+0x280. Reject duplicate underlying devices
   even through distinct handles. Bound display bits by device +0x2dc.
   Walk populated displays from +0x2e0 until null or count, checking
   **every visited display**, including those outside the mask. Require
   nonzero head masks bounded by +0x25c. Selected heads must be 0–3 and
   active at display +0x13f4 + head × 0x508.
3. `_nv003241kms` (`0x37b30`) tests byte zero for enable. Enable allocates
   a zeroed 0x90-byte request group, with at most eight selected display
   pointers and hardware head masks in 16-byte slots. `_nv000020kms`
   (`0x30070`) ORs active API heads' hardware masks at +0x13f0.
4. `_nv000073kms` (`0x300d0`) checks all active hardware heads of each
   included display. Device +0xc20 → HAL +0x108 receives the device,
   main-layer channel, display owner and pending output. A failed query
   or pending method rejects the request. Check the candidate first,
   then every existing overlapping group, including on disable. Failure
   frees the candidate and leaves the old list intact.
5. `_nv000744kms` (`0x31aa0`) removes whole groups intersecting on display
   identity and hardware mask. It disables a matching enabled lock group
   (`0x31130`) before unlink and free. Enable then links the new request
   at `.data+0x180` via node +0x80. The list retains display pointers,
   not the temporary ioctl buffer or per-file handles.
6. Matching (`0x2ff70`) uses the first display's lock group at +0x2a28.
   A matching group with more than one member sets +0x48 and enters
   `_nv000158kms` (`0x36ff0`). No match still permits success.
   `_nv002879kms` (`0x37896–0x378f9`) revisits saved requests during
   lock-group creation. `_nv002880kms` disables on teardown (`0x34f10`).
   Modeset `_nv003237kms` calls `_nv002902kms` at `0x608aa` to remove
   overlapping requests via the same removal helper.

## Original-instruction replay

Run `python3 -I analysis/closed-driver-580/fliplock_oracle.py /path/to/nvidia-modeset.ko`
with pyelftools and Unicorn. Thirteen rejection cases, single-display
enable/disable and two Linux result conversions pass. The fixture supplies
synthetic objects, allocation/free and pending-method responses. It checks
the converted hardware mask and preservation of a busy overlapping group.
It does not execute the full wrapper, copy helpers or physical lock programming.

## Port boundary

The replacement needs active API-to-hardware head mappings, channel-pending
queries, and lock-group creation, matching, teardown and modeset invalidation
under its own `nv_rs_modeset_files_mutex → nv_rs_modeset_owner_lock →
f->lock → nv_rs_kms_lock` ordering where applicable. Holding a table index
past owner unlock risks device reuse (see `ee9bf8564`). The hardware path
uses `0x30ea0`, `0x30aa0` and `0x30b10`, including HAL slots +0x10, +0xb8,
+0x58, +0x40 and +0xc8. Per-generation targets, timing and side effects
remain unverified. No replacement, QEMU or hardware parity is claimed.
