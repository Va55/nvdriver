# Display-engine progress (push-buffer GET) — REA and emulation contract

Status: bring-up emulation, derived from the stock 580.178.04 binaries only.
Scope: the two "wait for GPU progress" paths NVKMS runs while it brings up the
display core channel (`NVC67D`-class, e.g. `0xc67d` on Turing).

## What NVKMS actually waits on

`nvidia-modeset.ko` (local symbols) has one print of the failure:

```
strings -t x nvidia-modeset.ko | grep "waiting for GPU progress"
 125c10 Error while waiting for GPU progress: 0x%08x:%d %d:%d:%d:%d
```

The `.rodata` relocation at `.text+0x42edb` (`.rodata+0x2aeb8`) puts that format
in `_nv002887kms` (`0x42d60`), which is the *push-buffer space* wait. The same
function also identifies the memory:

```
42d78  mov 0xe0(%rdi),%rdx      ; chan->pushBufferPut
42d85  sub 0xd8(%rdi),%rax      ; minus chan->pushBufferBase
42d8c  mov %eax,%r12d           ; = bytes used in the push buffer
42d8f  cmp %eax,0xf0(%rdi)      ; chan->pushBufferSize (0xfd0)
42dc0  mov 0x98(%rbx,%rdx,8),%rax   ; chan->page[subDevice]
42dc8  mov 0x4(%rax),%ecx           ; ← the value it polls: page + 0x04
```

So the counter is a host-visible `u32` in the channel object page that
`NV_ESC_RM_MAP_MEMORY` of the channel handle returns (the same page this driver
already backs with real memory), **not** a BAR0 register and not an RM-side
counter:

| page offset | writer | meaning |
|---|---|---|
| `+0x00` | CPU (NVKMS) | PUT: last push-buffer byte offset it filled |
| `+0x04` | display engine | GET: byte offset the engine has executed |
| `+0x08` | CPU | first method word of the `0xfd0`-byte push buffer |

Evidence for the geometry: `_nv000750kms+0x22d` writes `chan+0xf0 = 0xfd0`
(usable bytes) and `+0x238` writes `chan+0xf8 = 0x3f2` (1010 free words); the
end pointer `chan+0xe8` is `base + 0xff8` (`+0x24a`); `_nv002731kms+0x64`
(`0x42bd4`) stores `put - base` at `page+0x00` for every subdevice after
`sfence`. One `0x1000`-byte page = 8-byte header + `0xfd0` methods + `0x28`
unused bytes.

### Wait 1 — push-buffer space (`_nv002887kms(chan, pushCount)`)

Called from the method pushers (`_nv000765kms`, `_nv000211kms`,
`_nv000827kms`, `_nv000385kms`) whenever `chan+0xf8` (free words) drops to the
number of words a method pair needs (2). Loop:

1. `used = put - base`.
2. If `used >= 0xfd0`: write the `0x20000000` end marker at `put`, reset
   `put = base`, kick, continue.
3. `maxGet = max over subdevices of page[subdevice]+4` (adjusted for wrap).
4. If `used >= maxGet`: `free = (0xfd0 - used) >> 2`; return once
   `free > pushCount`.
   Else (the GET wrapped past `used`): `free = ((maxGet - used) >> 2) - 1`.
5. If there is still no space and `maxGet != 0`, write the end marker, reset
   `put`, kick, and retry; if `maxGet == 0` and `chan+0xf4` (last kicked PUT)
   already equals `used`, only wait.
6. Wait: `nvkms_get_usec` + timeout (`0x4c4b40` = 5 s when `dev+0x9c8` is 0 or 7,
   else `0x1dcd6500` = 500 s) + `nvkms_yield` (= `schedule()`), then repeat.

The printed fields are `(class, chan+0xc, pushCount, freeWords, maxGet, used)`.
The observed `0x0000c67d:0 2:2:0:4040` is therefore class `0xc67d`, pushCount 2,
free 2 words, **maxGet 0**, used 4040 = `0xfc8` bytes (the buffer minus 8). With
GET never written, `maxGet == 0` and `chan+0xf4 == used`, so step 5 can never
take the wrap branch and the loop is a pure wait: the 5 s error repeats forever.

### Wait 2 — channel idle (after every push)

`_nv003155kms` (`0x63b70`, NVKMS's push-and-wait) kicks with `_nv002731kms`,
then loops per subdevice over the per-chip display HAL entry
`dev+0xc20->+0x108`. That entry is `_nv002846kms` (`.rodata+0x29580` slot
`+0x108`, installed by `_nv002652kms` from the `0xcc70..` chip table), which
sends RM control **`0xc3700104`** (20-byte params) to the device handle:

```
18665  lea -0x34(%rbp),%rcx     ; params
1867d  mov %edx,-0x34(%rbp)     ; +0x00 subDevice
18699  mov %rax,-0x30(%rbp)     ; +0x04 *(u64 *)(chan+0x8) (class in low word)
18691  movq $0x0,-0x28(%rbp)    ; +0x0c zeroed
186a6  cmpl $0x1,-0x24(%rbp)    ; +0x10 status == 1 → idle
```

`_nv003155kms` exits when status is 1 and otherwise keeps yielding with a 200 s
timeout (`0xbebc200` us). `_nv002891kms` is a third poller of the same
`page+0x04` word (surface channels), comparing it to `chan+0xf4`.

## Why the engine has to run asynchronously

`_nv002731kms` performs no RM call on the contiguous push-buffer path: it writes
the PUT into the mapped page and that is the kick. On the staged
(`chan+0x48 != 0`) path it sends `NV0080_CTRL_CMD_DMA_1805` *before* writing PUT,
so a control-driven GET update would always lag one push. NVKMS then spins in
`_nv002887kms` without re-entering the RM at all. The completion therefore has
to be published from an independent context, which is also what real hardware
does (its engine fetches the push buffer and writes GET back on its own).

## Emulation contract in this change

* `DisplayEngineState` records the channel PUT/GET words and answers the
  engine queries the later bridge will use (`engine_progress`, `channel_put`,
  `engine_idle`, `engine_all_idle`, `backed_channel_handles`). Part 1 supplies
  these primitives; this part adds the push-buffer replay model.
* `display_model::replay` decodes captured FIFO headers and data words into
  `SinkOp`s and tallies them in `Stats`. It is a shape/decoding model only; it
  does not execute methods against hardware.
* The kernel progress path is **not in this revision**. There is no
  `disp_engine_service()`, no 2 ms delayed work, and no `display_tick_ms`
  switch yet; those arrive with the part-3 modeset bridge. The `0xc3700104`
  idle control is still answered by the host dispatcher with `NOT_SUPPORTED`,
  so the idle-wait blocker is pending, not resolved.
* No hardware push-buffer execution is claimed: this change models and
  replays the captured stream shape, it does not run an engine.

## Boot-time `nvidia_rs_rt0` TASK_IDLE

`nv_rs_runtime_park_wait` (`kernel-open/nvidia/gpu_owner.c`) is the parked
runtime owner, not a hang: it drops `nv_rs_rm_api_lock`, completes
`runtime_ready` (the first-open latch the opener waits on) and then sleeps in
`wait_event_idle_timeout(..., 1 s)`. That state is `TASK_IDLE`
(`TASK_UNINTERRUPTIBLE | TASK_NOLOAD`), not `D`, so the parked worker does not
inflate the load average and an observed `D`-state task is **not** the
expected owner. It wakes on `runtime_stop_req`, `runtime_gr_reset_state`, or
`runtime_hshub_pending_seq`; the 1 s timeout is only a liveness re-check.

The teardown hazard is **unresolved**: level 9 (runtime) is also selected for a
direct `/dev/nvidia-rs-<bdf>` open when no runtime thread exists yet, and
`ga10x::open` calls `nv_rs_runtime_park(pci)` and then `end(gpu_id)` without
checking `nv_rs_runtime_is_owner_thread()`. Such an opener can boot GSP-RM,
find the park returning immediately (its task is not `runtime_task`), and tear
down the session it just booted, potentially under a concurrently starting
runtime thread. The owner-thread helper exists but is not yet wired into that
teardown.
