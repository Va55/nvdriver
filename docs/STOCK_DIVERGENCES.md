# Divergences from stock behaviour

Every place where nvdriver knowingly does something other than stock NVIDIA (580.178.04, or 620.73.04 for the 620
ABI) is listed here, with the stock reference, nvdriver's reason, and the symptom that should lead back to it. Stock
often does a thing for a reason nobody wrote down: when a bug looks unexplained, check this list for the area first.

Rules (AGENTS.md §1.4):
- A divergence is any behaviour that differs from stock on purpose: a shortcut, a simplification, a different
  mechanism, a missing step. Unknown or accidental differences are bugs, not entries.
- Each entry has a unique ID (`SD-<pr>`, or `SD-<pr>b`, `SD-<pr>c`, ... when one PR adds multiple entries; existing
  sequential IDs `SD-1` through the 200s keep their numbers and are never reused). The code site says `stock divergence SD-<id>`
  in its comment, so `rg 'SD-<id>\b'` finds both ends.
- When a divergence is removed, mark the entry **Closed** with the commit instead of deleting it.
- "Stock's likely reason" is a guess unless it cites a source; label it so.

Format: **Stock** (with source), **nvdriver**, **Why**, **Stock's likely reason**, **Suspect it when**, **Code**,
**Status**.

Entries arrive with the change that introduces the divergence, filed under a section for its area (Memory and BAR1,
Display, GSP, ...). New entries use their GitHub PR number (`SD-<pr>`, with a lowercase letter suffix `b`, `c`, ... for
additional entries in the same PR) so concurrent open PRs never collide on `test_stock_divergence_ids.py` (#2875).
Existing entries keep their original numbers.

---

## PCI error recovery

### SD-5185 — Bounded AER recovery for frozen or permanently failed links

- **Stock:** The shipped 580.178.04 `nvidia.ko` has a null `nv_pci_driver.err_handler` (`.data+0xf10` in the
  x86-64 module, with no relocation at that field).
- **nvdriver:** On a frozen link, rejects BAR I/O immediately and allows 250 ms for the bounded waits in
  `error_detected`. Reopens BAR I/O for the liveness check in `slot_reset` only after retirement, any
  diagnostic DMA quarantine, and peer containment succeed. A permanent failure closes the PCI lease
  before requesting worker retirement. A frozen CPU-RM engine that joined its Linux IRQ handlers can
  retain its backing through reset and stop its DMA producers after BAR0 verification with Bus Master off.
  CPU-RM teardown then enables Bus Master only for the remaining MMU flushes to a pinned page,
  including on Maxwell and Pascal engines without a deferred BAR1 hold. AER admission and suspend
  DMA revocation stay in force. Bus Master is disabled and drained before the flush page is released
  or PCI recovery restores normal DMA. If the drain fails, the engine keeps the flush page pinned.
  Slot reset drains deferred cold IRQ closes and verifies the PMC interrupt masks before opening
  the flush window. Maxwell clears its three interrupt enable registers directly. Pascal and
  GV100 use the clear aliases for the stall and non-stall banks.
  If slot reset fails after enabling memory decoding, it closes the PCI lease and gives in-flight
  MMIO 250 ms to drain before disabling decoding. It disconnects with decoding enabled if the drain
  cannot be confirmed.
  The post-reset RM lock wait is bounded. Confirmed retirement releases retained eviction
  reservations, revokes suspended static BAR1 DMA-BUFs before resume permits access again,
  and triggers reclamation of retired UVM backing.
  A GSP session whose DMA teardown cannot be confirmed remains quarantined.
- **Why:** The PCI error thread has to reach every affected device promptly while DMA and BAR1 remain contained.
- **Stock's likely reason:** Guess: stock may rely on internal RM recovery and leave PCIe disconnect handling to the PCI core.
- **Suspect it when:** A frozen GPU is disconnected after a short retirement or mapping-drain timeout.
- **Code:** `kernel-open/nvidia/pci_driver.c` (`nv_rs_aer_error_detected`, stock divergence SD-5185).
- **Status:** Open.

## PMU and FBQ

### SD-3224: a fault hold keeps GV100 scheduling paused and requeues recovery by channel group

- **Stock:** 580.178.04 reports Xid 62 for a halted power management unit (`_nv052650rm`, `0xa1875a`). It has no such
  hold.
- **nvdriver:** a per-GPU flag refuses channel enables and keeps the paused runlists disabled through engine close and
  memory clock restore, and a helper queues one recovery per running channel group. No runtime path sets the flag or
  calls the helper yet.
- **Why:** an engine close or a clock restore must not restart scheduling while a fault is still being recovered.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** channel enables fail with INVALID_STATE after a PMU fault.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`hold_sched_for_fault`, `recover_running_groups`), comment `stock
  divergence SD-3224`.
- **Status:** open.

### SD-3265: `PERF_BOOST` is validated but not applied on the CPU-RM path

- **Stock:** 580.178.04 `_nv058209rm` -> `_nv042113rm` -> `_nv058095rm` sets a boost for `BOOST_TO_MAX` and clears it
  for `CLEAR` (`_nv000124rm`).
- **nvdriver:** checks the command and the duration with stock's statuses and answers OK, without changing any clock
  or keeping a boost. GSP-RM GPUs take the control in `src/nvidia/kernel/gsp_route.rs` and are not affected.
- **Why:** this path has no timed clock boost to drive.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a program asks for a boost and the clocks do not rise.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`perf_boost`), comment `stock divergence SD-3265`.
- **Status:** open.

### SD-28 — Stricter `FAN_LOAD` reply validation (full caller copy and clean MSGQ framing)

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`_nv013403rm` `0x5736fc`–`0x573708`, `_nv028644rm` `0x574006`/`0x574015`, `_nv052433rm` `0xa07828`/`0xa07b60`, `_nv052461rm` `0xa06515`/`0xa065ab`, `_nv013281rm` `0x45d7e9`). After a synchronous post, `_nv052461rm` maps caller byte `+5` (`0` -> `OK`, `0x04`/`0x13` -> `0x65`, `0x15` -> `0x2a` -> `0x56`) without requiring a full caller copy (`flags & 2 != 0` copies `0x10` bytes into private scratch and leaves outbound `0` at `+5`) or clean MSGQ framing: `_nv013403rm` logs number/checksum mismatches (rejoining copy and retirement) and checks `length + 4` against element capacity (`0x5736fc`–`0x573708`), while `_nv028644rm` checks `unit >= 0x22` (`0x574006`) and `unit != 0 && bytes > 0x30` (`0x574015`), stopping queue drain without failing an earlier matched reply in the same pass.
- **nvdriver**: Generic `Transport::execute*` preserves stock return statuses (with `Transport::receive` leaving `MSGQ_TAIL` unchanged and returning `Ok(())` on those queue-rejected frames), keeps raw `ReplyCopy` separate, and tracks `irregular_messages` and `rejected_messages` separately (both saturating at `u32::MAX`). `classify_pmu_fan_load_reply` requires a published command on a healthy transport with `ReplyCopy::CallerFull` (`flags & 2 == 0` and full `surface_read` into the caller buffer) and zero newly irregular or queue-rejected MSGQ frames (`ExecuteOutcome::irregular == false`) during the execution call (including pre-publication waits) before returning `PmuFanLoadReply::AckOk` or trusting an explicit firmware rejection (`Rejected`); published short/uncopied replies, newly irregular or queue-rejected frames, timeouts (`0x65`), failed transports, or post-publication errors return `PmuFanLoadReply::Uncertain(0x8000_0000 | status)`. A GV100 power copy-out and the status request for the VFE variables (SD-211) with status OK count only by the same rule; else their record is not read (`pmu_send_built`, SD-186). Stock reads the record after status OK of any matched reply (`_nv012207rm` `0x941d5d`..`0x941db5`).
- **Why**: Fail closed for autonomous PMU fan ownership so an uncopied short reply (leaving outbound zero at `+5`), an irregular MSGQ frame, or a stuck queue-rejected MSGQ frame during a published `FAN_LOAD` cannot falsely confirm active cooling or release PMU fan ownership.
- **Stock's likely reason**: Guess: stock treats `_nv052433rm`'s short-copy flag and `_nv013403rm`/`_nv028644rm`'s framing and rejection diagnostics as non-fatal across all synchronous PMU RPCs and relies on higher-level RM dependency state rather than per-RPC copy/framing gates.
- **Suspect it when**: A `FAN_LOAD` load or unload classifies as `PmuFanLoadReply::Uncertain` even though `Transport::execute*` returned `Ok(NvStatus::OK)` (for example, firmware set `flags & 2`, or an irregular or queue-rejected MSGQ frame occurred during the same execution call).
- **Code**: `src/nvidia/src/gpu/pmu_fbq.rs` (`classify_pmu_fan_load_reply`, comment `stock divergence SD-28`).
- **Status**: Open.

### SD-240 — Confirm PMU detach with a complete reply and a valid event

- **Stock:** 580.178.04 `_nv052000rm` (`0x9f49ea`–`0x9f4a6d`) checks command status and then the caller's wait byte at `+0x10`. `_nv052461rm` can leave both bytes as posted on a private short copy, and `_nv013403rm` rejoins normal message handling after logging bad framing (SD-28). The `DETACHED` event clears the wait flag through `_nv021459rm`.
- **nvdriver:** A successful detach needs a full caller-buffer copy and clean message framing. A reply that asks the driver to wait also needs a `DETACHED` event that includes its checksum and passes the checksum and message-number checks. Ordinary queue consumption and diagnostics still run. Unconfirmed detach uses the existing reset fallback.
- **Why:** Untouched zero bytes or a corrupt event can otherwise turn a failed detach into a reported success and skip the fallback.
- **Stock's likely reason:** Guess: the unload procedure trusts its queue reader's normal status and event dispatch.
- **Suspect it when:** Driver shutdown resets the PMU after an incomplete detach reply or an irregular `DETACHED` event.
- **Code:** `src/nvidia/src/gpu/pmu_unload.rs` and `src/nvidia/src/gpu/pmu_fbq.rs` (`stock divergence SD-240`).
- **Status:** open.

### SD-29 — Session-bound `FAN_LOAD` enforcement and refusal of raw public `FAN_LOAD` dispatch

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`_nv052461rm`, `_nv013281rm`, `_nv027073rm`, `_nv027074rm`, `_nv052443rm`, `_nv052433rm`). `_nv052461rm` dispatches caller-constructed synchronous RPC buffers without refusing `(RM_PMU_UNIT_FAN, RM_PMU_RPC_ID_FAN_LOAD)` or consulting fan ownership state; `_nv013281rm` calls `_nv052461rm` (`0x45d824`) with a `0x14`-byte `RM_PMU_UNIT_FAN` (`0x12`) `RM_PMU_RPC_ID_FAN_LOAD` (`0x01`) packet carrying a one-byte `bLoad` boolean at `+0x10` per GPU without a transport instance ID, monotonic generation rollover gate, or summary-level topology invalidation.
- **nvdriver**: All public `Transport::execute*` routes refuse any `RM_PMU_UNIT_FAN` / `RM_PMU_RPC_ID_FAN_LOAD` (`0x12`/`0x01`) payload (`Err(NOT_SUPPORTED)` after failed-transport and minimum-length checks, clearing `last_execute_published` with zero I/O or buffer mutation). `FAN_LOAD` can be issued only through a `Gv100CoolingSession` bound to a live `(transport_id, PmuFanIdentity)` record kept private to `pmu_fbq`, which atomically validates binding and records `PmuFanOwnership` transitions before returning. `Gv100CoolingSession::new` commits the identity immediately; replacing a bound identity on reused `Transport` storage requires a `Transport::shut_down()` boundary (before `Transport::receive_init()` reactivates the queue) and a strictly higher `generation`; `receive_init()` consumes rollover permission and downgrades any `Loaded` state to `LoadUncertain` before `ready = true`; any change in the represented `VbiosFanTableSummary` invalidates `Loaded` to `LoadUncertain`.
- **Why**: Closes untracked raw `FAN_LOAD` bypasses in both load and unload directions, prevents stale or conflicting providers from erasing newer ownership or clearing teardown debt on a live queue, and prevents stale `FAN_LOAD` acknowledgements from surviving PMU reinitialization or same-class fan cooler/policy retargeting.
- **Stock's likely reason**: Guess: stock relies on monolithic RM internal module boundaries so only `OBJFAN` (`_nv027073rm`/`_nv027074rm`) calls `_nv013281rm` over `_nv052461rm`, rather than enforcing ownership accounting at the shared FBQ transport boundary.
- **Suspect it when**: A caller passing raw `(0x12, 0x01)` bytes to `Transport::execute*` receives `Err(NOT_SUPPORTED)`, `Gv100CoolingSession::new` returns `None` for a conflicting or stale generation without a prior `shut_down()`, or cooling confirmation drops after `receive_init()` or a VBIOS fan summary update.
- **Code**: `src/nvidia/src/gpu/pmu_fbq.rs` (`execute_with_scratch_gated`, `bind_fan_session`, `execute_bound_fan_load`, `receive_init`), `src/nvidia/src/gpu/fan_cooler.rs` (`Gv100CoolingSession`, comment `stock divergence SD-29`).
- **Status**: Open.

### SD-30 — Fail-closed `PmuFanOwnership` state machine with `LoadUncertain` and topology invalidation

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`_nv013281rm`, `_nv027073rm`, `_nv027074rm`, `_nv013279rm`, `_nv013280rm`, `_nv053003rm`, `_nv053004rm`). `FAN_LOAD` sends a `0x14`-byte RPC carrying a one-byte per-GPU `bLoad` boolean at `+0x10`, while dependency counters and setup state (`Fan+0x139`) are separate host bookkeeping with no ACK/uncertainty ownership record; outer `_nv013279rm` clears the unload return status after teardown (`0x45e4f0`) while `_nv027074rm` inspects the direct `FAN_LOAD` status (`0x45dcc3`), and no stock ACK reuse across fan topology changes is established.
- **nvdriver**: Models PMU fan ownership as a pure fail-closed `PmuFanOwnership` value state machine (`NotLoaded`, `Loaded`, `LoadUncertain`) where `Rejected` preserves prior state, any `Uncertain` outcome (including an ambiguous fresh unload from `NotLoaded`) enters held `LoadUncertain`, and `on_topology_change(true)` downgrades `Loaded` to `LoadUncertain` while keeping `is_held()` invariant. From `LoadUncertain`, a fresh acknowledged `FAN_LOAD(true)` (`AckOk`) restores `Loaded` (still held), while only an acknowledged `FAN_LOAD(false)` (`AckOk`) clears the held obligation back to `NotLoaded`.
- **Why**: Prevents an ambiguous load/unload or stale topology acknowledgement from silently releasing PMU fan ownership, permitting conflicting direct BAR0 fan overrides, or certifying autonomous cooling before confirmed release or fresh confirmation.
- **Stock's likely reason**: Guess: stock coordinates fan load/unload through internal `OBJFAN` dependency-callback lifecycles on a single monolithic RM instance, relying on PMU shutdown or manager rebuild to reset bookkeeping rather than tracking uncertain replies across decoupled callers.
- **Suspect it when**: Fan ownership stays held (`LoadUncertain`) after an ambiguous unload from `NotLoaded` or a VBIOS fan topology change — requiring an acknowledged `FAN_LOAD(false)` to release the held obligation (or a fresh acknowledged `FAN_LOAD(true)` to restore `Loaded`) — or refuses to treat a rejected/uncertain reply as cleared ownership.
- **Code**: `src/nvidia/src/gpu/fan_cooler/ownership.rs` (`PmuFanOwnership::transition`, `PmuFanOwnership::on_topology_change`, comment `stock divergence SD-30`).
- **Status**: Open.

### SD-36 — Transport-level `VOLT_RAIL` SET fixed-surface ownership, live `VOLT_SET_VOLTAGE` unretired tracking, and late partial-retirement retention

- **Stock**: 580.178.04 `nv-kernel.o_binary` (SHA256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`; `_nv012207rm` `0x941cc4`–`0x941d5d`, `_nv017944rm` `0x94246f`–`0x9424a0`, `_nv060974rm` `0x9c5fbc`–`0x9c5ff0`, `_nv052461rm` `0xa06515`, `_nv052441rm` `0xa07230`–`0xa0729f`, `_nv028625rm` `0x5726f2`, `_nv028653rm` `0x571fc0`–`0x572001`, `_nv013403rm` `0x5735f4`–`0x57363d` / `0x573678`–`0x5736f5` / `0x5737b0`–`0x573818` and length gate `0x5736fc`–`0x573708`, `_nv052433rm` `0xa076fa`–`0xa07709`, `_nv028656rm` `0x571de4` / `0x571dfd` / `0x571e20`–`0x571e41`, `_nv028651rm` `0x571cd0`–`0x571cfa`, `_nv052510rm` `0xa194fc` / `0xa1951d` / `0xa19562`–`0xa19575`, `_nv051847rm` `0x9f6f90`–`0x9f6fa2`). In these observed functions, only a reply-wait timeout (`0x65`) with a lookup hit transitions a sequence to untyped phase 3 via `_nv028625rm` (non-`0x65` wait errors at `_nv052441rm` `0xa07230` leave phase 2), with no `0x1e5770` fixed-surface lock (`_nv017944rm` clears `+0xa8` on return) and no per-RPC-kind unretired query for live `0x0e/0x02` (`_nv060974rm`); `_nv013403rm` logs MSGQ message-number and checksum mismatches (`0x5735f4`–`0x57363d`, `0x573678`–`0x5736f5`, `0x5737b0`–`0x573818`) and stores the wire number plus one at `0x5736e7`–`0x5736f5` before the subsequent length gate (`0x5736fc`–`0x573708`), copy, and reply matching/retirement; on the phase-3 path `_nv052433rm` (`0xa076fa`–`0xa07709`) ignores `_nv028653rm`'s return status and calls `_nv028656rm` unconditionally, where `_nv028656rm` clears the sequence entry (`0x571dfd`) unless its PMU-mode guard (`0x571de4`, `0x571e20`–`0x571e41`, matching `_nv028651rm` lookup at `0x571cd0`–`0x571cfa`) rejects when `PMU+0x56c` is set; and `_nv028653rm` ignores command-heap release status; while `_nv052510rm` tests saved interrupt bits `0x40` (`0xa1951d`) and `0x10` (`0xa19562`–`0xa19575`, conditional `+0x2a0` dispatch) separately and `_nv051847rm` (`0x9f6f90`–`0x9f6fa2`) separately branches on converted INIT status, no stock sticky transport-level Falcon-halt flag is observed on these paths.
- **nvdriver**: `pmu_fbq::Transport` adds `FixedSurface::VoltRailSet` and tracks all cancelled live `0x0e/0x02` sequence IDs via `cancelled_volt_set_mask` (`Transport::has_unretired_voltage_set`, classified from the original outbound request before any wait or copy). Disjointness between `VoltRailSet`, `VoltRailStatus`, and live `0x0e/0x02` relies on the caller-tagging precondition: group `VOLT_RAIL` `CMD_SET` callers must explicitly pass `FixedSurface::VoltRailSet` (an unscoped group timeout leaves the `VoltRailSet` owner unset), and live `0x0e/0x02` callers must remain unscoped (scoping a live `0x0e/0x02` as `VoltRailSet` records both the `VoltRailSet` owner and the `cancelled_volt_set_mask` bit). `Transport::receive()` checks per-element MSGQ framing validity (`message.number == expected && checksum_ok`, independent of the saturating `irregular_messages` counter) before matching or retiring a mutating voltage owner (`VoltRailSet` or live `0x0e/0x02`): an active mutating voltage match refuses with `Err(INVALID_STATE)` before completing `pending`, while a corrupt late frame naming a cancelled mutating voltage owner is never retired or released — inside any `Transport::poll()` waiting pass (memory, queue, reply, or public `wait`, including its post-expiry pass; scope restored on every exit including errors), `receive()` retains the cancelled owner, keeps `ExecuteOutcome::irregular == true` (so `FAN_LOAD`/SD-28 still classifies as `Uncertain`, with no false ACK), and continues draining so clean replies and events (such as unload `DETACHED`) for other waiters complete normally, whereas direct `receive()`, IRQ service, and `try_acquire_*` refuse immediately with `Err(INVALID_STATE)`. Same-object reinit requires expected continuation `next_number` and refuses restarted-at-1 voltage replies. A generic `next_number` reset on `shut_down()` is held independently pending firmware/stock evidence. `Transport` further exposes `Transport::has_unretired_voltage_mutation_or_rail_set` (combined same-session live `0x0e/0x02` or `VoltRailSet` predicate), `Transport::try_acquire_voltage_set` (one bounded service pass shared with `try_acquire_fixed_surface`), `Transport::execute_outcome` (delegating to `execute_with_scratch_outcome`), and sticky `voltage_authority_lost` (`Transport::has_lost_voltage_authority`) latched in `shut_down()` before clearing records when an active or cancelled live `0x0e/0x02` or `VoltRailSet` is abandoned (rejecting voltage and `VoltRailSet` reacquisition with `Err(INVALID_STATE)` on the same `Transport` across `receive_init()` while leaving unrelated traffic and `VoltRailStatus` independent and keeping `has_failed()` unchanged), and `Transport::is_falcon_halted` / `Transport::mark_falcon_halted` (sticky validated PMU Falcon halt evidence separate from generic `has_failed()`, calling `mark_failed()` without clearing voltage debt or lost authority). On clean-framed late reply, `cancelled_mask` clears before `retire()` while fixed voltage surfaces (`VoltRailSet` and `VoltRailStatus`) and live-voltage tracking release only after `retire()` succeeds, so a late partial-retirement failure retains ownership (`VoltRailSet`, `VoltRailStatus`, or live `0x0e/0x02`) and keeps the retained sequence ID reserved in `sequence_in_use()` across 64-sequence wrap. Fan cooler and THERM surfaces release when the cancelled entry is taken, before `retire()`. Empty tracking or `has_lost_voltage_authority() == false` on a freshly constructed `Transport` does not prove retirement across a replaced transport or session boundary, and does not resolve FBQ wire stale-sequence aliases (`+0x14` carries no wire generation/cookie).
  For any MSGQ frame with a bad checksum, advance the previous expected message number by one after `MSGQ_TAIL` advances successfully. A rejected frame that stays queued leaves the expectation available for its next read. A checksum-valid frame still supplies its wire number for resynchronization.
  The runtime `pmu_handle_halted_cpuctl` records a validated CPUCTL halt even when FBQ has already failed. The existing ICD log runs only before FBQ has failed.
  If the third `MSGQ_HEAD` read of `receive()` fails or is invalid, or a write of `MSGQ_TAIL` fails, put `next_number`,
  `irregular_messages` and `execute_irregular` back before returning the error. The message is still queued.
- **Why**: Prevent host overwrites of `SS_OFF_VOLT_RAIL_SET` (`0x1e5770`) while a cancelled `VOLT_RAIL` `CMD_SET` remains unretired, prevent a corrupt MSGQ element (whose checksum or sequence number is invalid and whose `+0x14` sequence byte may alias another owner) from falsely completing or retiring a mutating voltage command without aborting unrelated waiting passes (including `execute*` and public `wait`) on that consumed frame, expose exact per-sequence retirement visibility and copy/framing evidence for live `0x0e/0x02` voltage mutations without inferring release from counters, queue movement, or matching GET samples, block same-object voltage reacquisition after a dirty `shut_down()` sweeps away unretired voltage commands, and avoid clearing fixed-surface (`VoltRailSet`/`VoltRailStatus`) or live-voltage ownership on a failed late retirement while preserving generic reply matching, `FAN_LOAD` irregularity evidence, and `VoltRailStatus` reply validation, without setting `Transport::has_failed()`. Separately record validated PMU Falcon-halt evidence via `mark_falcon_halted()` so only explicit halt recording sets both `is_falcon_halted()` and `has_failed()` (without clearing voltage debt or lost authority), while plain `mark_failed()` and non-zero INIT status in `receive_init()` continue to set `has_failed()` alone, and voltage-tracking / dirty-shutdown paths do not set `has_failed()` or alter generic/`FAN_LOAD` behavior or `VoltRailStatus` framing. Counting a checksum-bad frame only after tail advancement lets a subsequent clean voltage reply match even after corrupted unrelated traffic.
  Putting the bookkeeping back lets a clean reply that is still queued retire on a later read.
- **Stock's likely reason**: Guess: stock relies on upper-layer RM serialization rather than transport-level fixed-surface or per-RPC-kind cancellation tracking, and treats MSGQ framing mismatches, queue-tail retirement errors, and `_nv052443rm` shutdown sweeps as diagnostic or non-latching.
- **Suspect it when**: `try_acquire_voltage_set()` returns `STATE_IN_USE` after a timed-out live `0x0e/0x02` SET or `VoltRailSet`-scoped `VOLT_RAIL` SET, `try_acquire_fixed_surface(VoltRailSet)` or `execute_with_scratch_for_fixed_surface(..., VoltRailSet)` returns `STATE_IN_USE` while a timed-out `VoltRailSet`-scoped owner remains unretired (caller-tagged only: an unscoped live `0x0e/0x02` timeout alone does not block `VoltRailSet`-only acquire/execute, and an unscoped group `VOLT_RAIL` `CMD_SET` timeout does not attach `VoltRailSet` ownership), direct `receive()` / `try_acquire_*` / active mutating voltage `execute*` returns `Err(INVALID_STATE)` on an irregular MSGQ frame matching a mutating voltage owner (live `0x0e/0x02` or `VoltRailSet`-scoped), voltage or `VoltRailSet` reacquisition/execution returns `Err(INVALID_STATE)` after a dirty `shut_down()` on the same `Transport`, a waiting `execute*` or `wait()` pass drains a corrupt late voltage frame with `irregular == true` while the voltage owner stays held, `has_unretired_voltage_set()` remains `true` until a clean-framed late reply retires, or a late retirement with an unreadable queue head or invalid heap offset keeps `VoltRailSet`/`VoltRailStatus`/live-voltage tracking held and its sequence ID reserved while refusing duplicate re-retirement.
- **Code**: `src/nvidia/src/gpu/pmu_fbq.rs` (`FixedSurface::VoltRailSet`, `Pending::is_mutating_voltage_command`, `Pending::is_mutating_voltage`, `Transport::has_unretired_voltage_set`, `Transport::has_unretired_voltage_mutation_or_rail_set`, `Transport::has_lost_voltage_authority`, `Transport::is_cancelled_mutating_voltage_owner`, `Transport::is_falcon_halted`, `Transport::mark_falcon_halted`, `Transport::try_acquire_voltage_set`, `Transport::execute_outcome`, `Transport::shut_down`, `Transport::poll`, `Transport::receive`, `Transport::keep_queued`, `Transport::store_msgq_tail`, `Transport::sequence_in_use`, comments `stock divergence SD-36`).
- **Status**: Open.

### SD-46 — Refuse `runtime_pmu_volt_load` retries before `THERM`/`VOLT_DEVICE` staging while `VOLT_RAIL` `CMD_SET` is unretired

- **Stock**: 580.178.04 `nv-kernel.o_binary` (SHA256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`): in the inspected local disassembly of `_nv060700rm` (`0x9d6cc0`–`0x9d6d9e`, `ev_d0d1add0264c6f85c1cddcd696d74843e26b68f330f089fbbc46480bbd61928c`), `VOLT_DEVICE` (`+0x160`), `VOLT_RAIL` (`*+0x158`), and `VOLT_POLICY` (`+0x400`) are dispatched in sequence via `+0xd8` with no local check for an unretired `VOLT_RAIL` super-surface command before `VOLT_DEVICE` or `VOLT_RAIL`; `_nv060968rm` (`0x9caf6b`–`0x9cafa8`, `ev_3f860d8cdf464f501c759ec0c862292de140d9d79e960607b589187b88a3fe59`) binds `VOLT_RAIL` `set` (`0x1e5770`, `0xa20` B) and `getStatus` (`0x1e6da0`, `0xc10` B); `_nv017944rm` (`0x9423d2`–`0x9424a7`, `ev_405bb22a95b89e46befe2d8c96c2dda2b99ead49e13b0d695b8df7830f605269`, sole `bCopyOut = 0` caller of `_nv012207rm` at `0x942489`) sets its local re-entrancy byte `+0xa8 = 1` (`0x9423df`), clears `bSet (+0xa1) = 0` (`0x94246f`), and unconditionally clears `+0xa8 = 0` (`0x9424a0`) on return even after a `0x65` timeout; in `_nv012207rm` (`0x941cc4`–`0x941d62`, `ev_9b57e3316c53d5fd04bddc9fc4efdc456e4014848e38ea2cedd86827530dab00`), the super-surface copy (`0x941d00`–`0x941d36`) and queue-1 synchronous post (`0x941d53`–`0x941d62` -> `_nv052461rm`, `ev_6cda56515abfb553c1715346e378670a0e3df241bb8153f8c3098eaeb72029d6`) perform no local check against unretired published sequences (in `_nv052441rm`, reply-wait `0x65` timeout at `0xa06e66` -> `0xa07258` enters phase 3 via `_nv028625rm` `0x5726f2` on lookup hit, `ev_c50c5e9fcd9f6832affcfaafcf50d781e21ceb47d4c199b2c84e91231550a00e` / `ev_588a6f4ca38704cb02e78202a67ff99044e1d5a0b97e4e84947043cc35261e2d`, whereas non-`0x65` wait errors at `0xa06e73` -> `0xa07230` exit without phase-3 cancellation). Outer RM dependency/callback gating and whether stock ever retries group uploads against the same live PMU session are not established by these local disassemblies.
- **nvdriver**: `runtime_pmu_volt_load` validates `VID0_PWM_0/1` before transport activity. SD-47 replaces the load path's fixed-surface acquisition with `pmu_acquire_voltage_authority`, which calls `Transport::try_acquire_voltage_set` before THERM or voltage staging. A failed transport, pending command, or latched loss of voltage authority returns `INVALID_STATE` without service. An unready transport returns `NOT_READY`. With a held rail or live SET, the acquisition makes at most one nonblocking IRQ check and services pending work once if indicated. It returns `STATE_IN_USE` if a mutation remains held after successful service or if the IRQ check reports no work. Service errors propagate, and successful retirement requires a fresh valid PWM pair before staging. `pmu_finish_rpc_status` preserves the RPC encoding and checks Falcon halt on a nonzero result after releasing the transport borrow. Admission refusal returns `(st, (st & 0xff) << 8)` and issues zero staging writes or LPQ posts. `pmu_exec_unit_grp_rpc` selects `Some(FixedSurface::VoltRailSet)` once for `UNIT_VOLT + CLASS_VOLT_RAIL + !copy_out` (`CMD_SET`) so both initial and update `CLASS_VOLT_RAIL` SET posts acquire `FixedSurface::VoltRailSet` on cancellation while preserving `0x0400_6500` on an actual second-SET timeout and keeping `FixedSurface::VoltRailStatus` independent.
- **Why**: Prevent a startup retry or teardown `!pmu_volt_loaded` restore from overwriting the live `0x1e5770` `VOLT_RAIL` `CMD_SET` staging buffer or issuing upstream `THERM`/`VOLT_DEVICE` staging writes and LPQ posts while an unretired first or second `CLASS_VOLT_RAIL` SET may still be read by the PMU.
- **Stock's likely reason**: Guess: stock may rely on outer dependency/teardown flows rather than local per-surface retry gates inside `_nv060700rm`, `_nv017944rm`, or `_nv012207rm`; outer caller and retry behavior is not established here.
- **Suspect it when**: A `runtime_pmu_volt_load` retry (startup or teardown `!pmu_volt_loaded` restore) returns `(0x63, 0x6300)` (`STATE_IN_USE`), `(0x55, 0x5500)` (`NOT_READY`), `(0xc0, 0xc000)` (`INVALID_STATE`), or `(0xd6, 0xd600)` (`NOT_SUPPORTED`) before `runtime_pmu_therm_load` runs instead of staging `THERM_DEVICE` (`0x0800_xxxx`) or overwriting `0x1e5770`.
- **Code**: `src/nvidia/kernel/pmu_bringup.rs` (`pmu_finish_rpc_status`, `pmu_acquire_fixed_surface`, `pmu_exec_unit_grp_rpc`, `runtime_pmu_volt_load`, comment `stock divergence SD-46`).
- **Status**: Open.

### SD-47 — Same-session PMU voltage authority, strict reply validation, and bracketed PWM corroboration

- **Stock**: 580.178.04 `nv-kernel.o_binary` (SHA256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`) submits live `VOLT_SET_VOLTAGE` from `_nv060974rm` (`0x9c5fbc..0x9c5fef`) and the group SET from `_nv012207rm` (`0x941d00..0x941d62`, see SD-46) via synchronous queue-1 RPCs through `_nv052461rm`. The local upload path in `_nv060700rm` (`0x9d6cc0..0x9d6d9e`) dispatches device, rail and policy uploads without a combined outstanding-SET check or post-retirement PWM resample.
- **nvdriver**: `runtime_pmu_volt_load` validates `VID0_PWM_0/1` before transport service. Admission checks unretired live `0x0e/0x02` SETs, unretired `VoltRailSet` commands and sticky same-session loss of voltage authority. A held mutation permits at most one nonblocking service pass. Successful acquisition after a held mutation requires a second valid register pair. The resulting period and floor-clamped boot voltage feed staging. Initial or fresh invalid PWM returns `(0x80, 0x80)`. Admission refusal keeps the first-rail diagnostic and performs no BAR2 staging writes or LPQ posts.
  - **PWM readiness:** Stock separates PWM duty from completion in `_nv059253rm` (`0xa8a21f–0xa8a24c`). Boot and VOLT setup retry a pending reading at most three times, 100 µs apart. If the initial PWM or the fresh sample after a held command retires cannot be used, VOLT keeps its previous load flags because staging has yet to begin. An unset flag leaves power-only setup eligible to retry.
  - **Failed PMU:** An active retune saves a 555 MHz ceiling when its failed-transport fallback cannot verify the PWM. Later readings can lower a saved cap, and releasing it requires PMU authority. An idle wake with unreadable PWM waits for another tick.
  - **Voltage after a halt:** Stock's synchronous LOGIC rail getter `_nv060955rm` (`0x9cbc02..0x9cbc49`) writes the result only after a successful reply. Its halt handler `_nv052476rm` (`0xa1a990`) handles diagnostics and recovery. Because nvdriver also caches the reading for Linux hwmon, `in0_input` could keep showing the last PMU confirmation after a halt. The first confirmed halt now revokes that GPU's reading during the detecting tick. A failed transport clears the worker's cached confirmation. Settled VID can publish a fresh setting. Invalid VID revokes the reading and pending VID lets a fresh entry age without restoring a revoked one. Opening or stopping a PCIe GV100 worker session clears the cached voltage. The adapter discards voltage from diagnostic samples before open and retiring ticks after stop while preserving other fields. Voltage staged during startup becomes readable only when that session is ready.
  - **Strict replies:** a live voltage SET (`0x0e/0x02`) or reading (`0x0e/0x04`) counts only from a published reply that was copied to the caller in full and had a regular message frame (`pmu_exec_volt_rpc_strict`). Stock takes the status byte of any matched reply (`_nv052461rm` `0xa065ab`): a short reply leaves that byte as sent (`_nv052433rm` `0xa07828..0xa07858`), and a wrong frame number or checksum is only logged (`_nv013403rm` `0x573608..0x5736e1`, `0x5737b0..0x573818`). Symptom: the PMU VOLT log line shows `get=0x40` or `set=0x40`.
  - **Unretired SET:** while a voltage SET has no matched reply, runtime scaling uses no cached voltage and sends no second SET, and a loaded restore stays pending (`pmu_volt_transport_state`, `pmu_volt_cached_uv_eligible`). One nonblocking service pass may retire it when a late clean reply is there. A reply with a wrong frame number or checksum never retires it (SD-36), so this then lasts for the session. Symptom: clocks stay at the PWM fallback, the unload note `504d007b` appears, and the rail stays raised after unload.
  - **A start that did not raise the rail:** if a voltage went out at this start and no raise was measured, the 1 Hz tick tries again while the GPU is active and the target clock needs more than the boot rail (`retry_startup_volt`). A restore record of an earlier open is no reason to try. After a failed try it waits 1, 2, 4, 8, 16 and then 32 s, also when the PMU refuses, and after 8 tries it stops until the next load. After such a start each tick has one deadline of 4 s for all its PMU waits together (`TICK_PMU_US`: the try, each voltage step that a late raise allows, and the power reading), because the same thread serves GR resets and HSHUB updates, whose requesters give up after 5 s. What does not fit waits for a later tick, and the next try goes on from the voltage that it measures. With less than 2 s left the power is not read, and the ceiling of the power limit stays where it is until the next tick, unless a reading had failed before (SD-186). On a board without input limits the same holds for a reading that this deadline cuts short, until the next try about 1 s later; on one with them that reading has failed (SD-186). A try counts only if the rail, measured in that try, is high enough for the clock. Until then every write of the GPC clock stays at the cap of the boot rail (`clamp_p0_gpc_ndiv_for_volt_cap`). After a late raise the ceiling of the power limit goes to the new clock in one step, but only if nothing has lowered it and the power is more than 10 W below the limit (`PowerCapGovernor::follow_late_raise`). Symptom: the clock stays at 1110 or 930 MHz for up to about 95 s (and up to 4 s more for each try), or until the next load. This time starts with the first try, not with the load: an idle GPU or a target clock that the boot rail carries delays that try for as long as it lasts.
  - **Measured startup raise:** `runtime_pmu_volt_init_and_scale` reads `VID0_PWM_0/1` before and after each voltage reading (`runtime_pmu_volt_sample_verified_status`). It takes the boot voltage and the raised voltage only when both PWM reads are settled and equal and agree with the PMU within one 6,250 uV step, and it reports a raise only when the lower of the two values reaches the target. Once a SET went out, a startup voltage counts as confirmed only from such a reading after the last SET; an acknowledgment alone is not enough. Symptom: no raise is reported although the log line shows `set=0x0` and a higher PWM value.
  - **Measured restore:** `runtime_pmu_volt_restore_to` takes a bracketed measurement before it sends a SET, in the same way as startup. If that one fails its check, it sends none. It takes a fresh measurement only when its last SET is less than one step from the target, each SET was acknowledged, and the connection to the PMU is still usable; if no SET is needed, the first one decides. It reports success only when both values of the deciding measurement are less than one step from the target. Otherwise the retained record keeps the highest of its earlier value, the voltages sent and the valid PMU readings, also a reading whose check against the PWM fails. A PWM value counts only from a measurement that passed its check, and from the fresh one only if the connection is still usable after it. At startup, a reading is taken after the SETs only if every one was acknowledged and the connection is still usable; its PMU value then also counts if its check fails. A boot reading that fails its check is not recorded, and startup then sends no SET. Symptom of a restore whose measurement fails: the unload note `504d007b` although no SET is outstanding; the record is kept for a later try.
  - **Rollback authorization:** A PMU voltage rollback requires the standard GV100 PWM configuration (period 160, base 300,000 µV, scale +1,000,000 µV and unit duty stride). Read it from the default LOGIC device or use the same fixed profile when a usable VBIOS has an explicitly absent voltage-device table (SD-215). The starting PWM must be settled at that period before staging or stepping, the loaded configuration must use that period, and both final voltage readings must remain inside the board limits. Startup and runtime SETs require the same board, uploaded and settled live PWM profile so the driver only starts changes it can restore. Ordinary VOLT table loads can still serve power setup. A PMU reading outside the board limits can trigger one corrective SET even within one PWM step of target. The SET uses the normal authority and live rail limits. Both readings must be in bounds after it, or recovery stays pending. Symptom: startup can log `set=0x40` for an unsupported board or loaded profile at live period 160 if it reaches the SET helper after the live rail limit check. A successful GET with another live period, including one already present at LOAD, can leave `get=0x0 set=0xffff`.
  - **Clock admission and rollback:** Before a fresh startup SET, all four saved clock requests must fit the lower of the measured startup endpoint and the rollback floor. The floor is the clamped rollback target minus 6,249 µV, bounded by the safe minimum. Each verified endpoint must be strictly less than 6,250 µV from the target. Before restoring the LOGIC rail, the driver confirms GV100 identity and checks all four locked clock requests against that floor. A saved baseline permits clock reductions before the SET. After a verified rail restore, the driver checks the saved requests against the lower measured endpoint and restores clocks without writing PWM. With no snapshot, it rereads live requests against the same endpoint. Pending voltage can make an untouched original baseline eligible for recovery. Incomplete recovery preserves the available original clock snapshot and voltage record, including across device removal. If the rail is verified but clocks cannot be restored or verified, the voltage record keeps its target and records the verified upper endpoint as its current voltage. An incompatible saved snapshot can leave recovery pending and keep the module pinned after the rail is restored. The stock SET helper above does not check clocks locally. A failed verification leaves the `504d007b` note and recovery pending.
  - **One direction per call:** `runtime_pmu_volt_ensure_for_ndiv` only raises and `runtime_pmu_volt_step_live` only lowers. A failed raise still adds the highest voltage it sent or measured, its start included, to the retained rollback record. A transport error is never followed by a reading that would count it as done.
  - **Measured runtime steps:** `runtime_pmu_volt_ask` takes a bracketed measurement before its first SET and, if it sent one, another after the last, with the same PWM period. A raise steps from the lower of the two measured values, a drop from the higher one. It sends nothing if the target lies between them. It reports the lower value after its steps, and no voltage if the target lies between the two values or if a drop ended with the lower value at the target and the higher one still above it. A reading that fails its check confirms nothing, but in a request to raise a higher PMU value is kept for the restore record. Symptom: runtime scaling has no voltage and the clocks stay at the PWM fallback, although the PMU gives a plausible reading.
  - **Limits of runtime steps:** a target at or below the cached voltage is taken without a new measurement (`runtime_pmu_volt_ensure_for_ndiv`), as long as no SET is unretired. A SET that is acknowledged but shows no measured effect is sent again at every tick, without the pause of `VoltAskPacing`; no automatic target triggers this. A request to lower the rail to a voltage that is not a whole PWM step is never confirmed, because the PWM ends up to one step above it: one SET to the same voltage and two readings at every tick. The clock table and the override give whole steps only, so this needs a VBIOS minimum above 650,000 uV or a boot voltage above 750,000 uV that is not a whole step.
- **Why**: Retiring a prior SET can change the live PWM while a retry is waiting. Early refusal protects both voltage mutation paths and prevents staging from using the earlier PWM sample.
- **Stock's likely reason**: Stock may rely on outer perf/sequencer dependencies and PMU serialization. The cited local routines leave that ordering unresolved.
- **Suspect it when**: A startup or unloaded restore retry returns `(0x63, 0x6300)` while a live SET is outstanding, or returns `(0x80, 0x80)` when a late reply retires the mutation but the fresh pair is invalid.
- **Code**: `src/nvidia/kernel/pmu_bringup.rs` (`pmu_acquire_voltage_authority`, `read_vid0_pwm_pair`, `pmu_read_vid_pwm`, `runtime_pmu_volt_load`, `volt_rollback_profile_allowed`, comment `stock divergence SD-47`), `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`vbios_volt_authority`).
- **Status**: Open. The guard covers the same transport session and the load path. A replacement transport cannot know about an unretired SET of the one before it; that remains open.

### SD-214 — GV100 voltage rail equations come only from a version 1 VBIOS table

- **Stock**: 580.178.04 `_nv000277rm` (0x2a91d7..0x2a91e8) chooses the parser of the `VOLT_RAIL` table by the high half of its version byte: 1 `_nv000915rm`, 2 `_nv000916rm`, 3 the function at 0x2a5db0; any other version is an error. The rail's equations come from that parser.
- **nvdriver**: Reads the equations from version 1 only. For versions 2 and 3, and when the table cannot be read, the row it sends to the PMU names none for the five limits (0xffff) and the dynamic power (0xff), and equation 0 for the leakage. The group itself is still sent, because its other values do not come from this table.
- **Why**: Versions 2 and 3 have other fields. The three boards at hand (two Quadro GV100, one Tesla V100 PCIe) have version 1, so a second parser could not be checked against what stock sends.
- **Stock's likely reason**: Guess: one driver serves boards with each table version.
- **Suspect it when**: On a GV100 whose rail table has version 2 or 3, the PMU halts at 0x257ae of its code after PMGR LOAD: it stops at a rail without a minimum voltage equation. This driver does not send that LOAD today, so nothing is seen yet.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`volt_rail_equations`, comment `stock divergence SD-214`), `src/nvidia/src/gpu/pmu_volt.rs` (`VoltRailEquations::NONE`).
- **Status**: Open.

### SD-5392: `pmu_fbq` fails closed with `Err(INVALID_STATE)` on PRI-fault or bus-loss register reads and skips `MSGQ_TAIL` after a faulted `MSGQ_HEAD`

- **Stock**: In 580.178.04 `nv-kernel.o_binary` (`_nv052433rm`, `_nv013398rm`/`_nv013399rm`, `_nv028653rm`, `_nv013395rm`/`_nv013406rm`), BAR0 reads of `MSGQ_HEAD`, `MSGQ_TAIL`, and command-queue head registers are consumed directly without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words: `receive_init` returns `Ok(INVALID_STATE)` for any non-zero `MSGQ_TAIL`, and `receive_inner` reads `MSGQ_TAIL` after `MSGQ_HEAD` before validating either word.
- **nvdriver**: `pmu_fbq` routes all nine `io.read32` sites through private `read32_checked` (using `bar0_poll::is_pri_fault_word`), failing closed immediately with `Err(INVALID_STATE)` (`0x40`): `receive_init` returns `Err(INVALID_STATE)` instead of `Ok(INVALID_STATE)` on a faulted `MSGQ_TAIL` (leaving valid non-zero `MSGQ_TAIL` semantics unchanged), and `receive_inner` returns immediately on a faulted `MSGQ_HEAD` without issuing the subsequent `MSGQ_TAIL` read.
- **Why**: A PRI fault or bus loss must fail closed as a transport error rather than returning a non-error status, issuing redundant BAR0 reads against a faulted aperture, or corrupting queue head/tail bookkeeping.
- **Stock's likely reason**: Guess: stock assumes the BAR0 register aperture is healthy during PMU queue polling and treats queue head/tail reads as plain scalar words.
- **Suspect it when**: `Transport::receive_init` returns `Err(INVALID_STATE)` instead of `Ok(INVALID_STATE)` on a faulted `MSGQ_TAIL`, or `Transport::receive` skips the `MSGQ_TAIL` read after a faulted `MSGQ_HEAD`.
- **Code**: `src/nvidia/src/gpu/pmu_fbq.rs` (`read32_checked`, `receive_init`, `receive_inner`, comments `stock divergence SD-5392`).
- **Status**: Open.

### SD-215 — GV100 `VOLT_DEVICE` PWM limits are clamped to 650–1,050 mV instead of stock's 300–1,300 mV

- **Stock**: 580.178.04 `_nv000275rm` (`0x2a92d7`/`0x2a9489`/`0x2a990e`/`0x2a9931`) decodes 24-bit `VOLT_DEVICE` bounds and `_nv060674rm` (`0x9cfe55..0x9cfe68`) copies them into `VOLT_DEVICE` (`0x0e/0x00` class `0x13`, 300–1,300 mV on Quadro GV100 and V100 PCIe); PMU `voltDeviceRoundVoltage` (`0x22783`, `0x227ce..0x227e6`) clamps rounded voltages into `[voltageMinuV, voltageMaxuV]`.
- **nvdriver**: Intersects the default LOGIC PWM device bounds with `[650,000, 1,050,000]` µV (`MIN_SAFE_VOLT_UV..MAX_SAFE_VOLT_UV`). A null device pointer on a usable BIT 'P' keeps those limits. Skipped or failed capture, an unusable table view, a damaged table, or a disjoint range blocks voltage SETs.
- **Why**: Keeps a hard floor and ceiling on the PWM rail inside the PMU even if a limit calculation underflows or requests a higher voltage.
- **Stock's likely reason**: Guess: stock exposes the full hardware PWM range so lower idle V/F points and higher boost bins round inside the device range without clamping.
- **Suspect it when**: V/F points computed by `PERF LOAD` below 650 mV round up to 650 mV (producing equal voltages on adjacent low-clock points), or a voltage above 1,050 mV is clamped.
- **Code**: `src/nvidia/src/gpu/pmu_volt.rs` (`write_volt_device_pwm_entry`, comment `stock divergence SD-215`); `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`vbios_volt_bounds`).
- **Status**: Open.

### SD-292 — GV100 `VOLT_POLICY` sends single-rail type 1 instead of stock's multi-step type 4

- **Stock**: 580.178.04 `_nv060722rm` (`0x9d5400..0x9d5460`) builds `VOLT_POLICY` (`0x0e/0x00` class `0x14`) as type `4` (`VOLT_POLICY_TYPE_SINGLE_RAIL_MULTI_STEP`, PMU `0x25f70..0x25f92`), with `interSwitchDelayus = 200` and `rampUpStepSizeuV = 50,000` (observed on Quadro GV100 and V100 PCIe).
- **nvdriver**: Sends type `1` (`VOLT_POLICY_TYPE_SINGLE_RAIL`, `_nv060721rm` `0x9d4bb0`, PMU `0x25f37`) with `railIdx = 0`.
- **Why**: The driver already steps the rail in increments of at most 25 mV (`next_volt_step_uv`) with settle waits between RPCs.
- **Stock's likely reason**: Guess: stock delegates multi-step voltage ramps to the PMU policy in a single `VOLT_SET_VOLTAGE` RPC.
- **Suspect it when**: A single `VOLT_SET_VOLTAGE` jump larger than 50 mV is issued without host-side stepping, or a PMU consumer inspects `VOLT_POLICY` type `4` ramp fields (none observed after `PMGR LOAD`).
- **Code**: `src/nvidia/src/gpu/pmu_volt.rs` (`write_volt_policy_single_rail_entry`, comment `stock divergence SD-292`).
- **Status**: Open.

### SD-219 — GV100 no-raise startup VOLT, CLK groups and `PERF LOAD` are opt-in

- **Stock**: 580.178.04 uploads `VOLT_DEVICE`, `VOLT_RAIL`, and `VOLT_POLICY` in `_nv060700rm` (`0x9d6cc7..0x9d6d94`), issues `VOLT_LOAD` in `_nv060702rm` (`0x9d7259..0x9d727c`), and on recorded GV100 starts (Quadro GV100 and V100 PCIe) sends `UNIT_CLK` (`0x0d`) BOARDOBJGRP SET classes 1..=5 (`Domain`, `Prog`, `Adc`, `Nafll`, `VfPoint`, with `Adc` before `Nafll`, `Prog` in `_nv020005rm` `0x1a6187..0x1a61ad`, and scratch `max(header, entry)` via `_nv017931rm` `0x942872`/`0x942879`) plus class 6 (`FreqController`) without gating on a startup voltage raise. In class 2 (`Prog`), recorded captures show `25`–`29` non-zero byte differences at entry offsets `+0x0f`, `+0x63`, `+0x67`, and on some boards `+0x5f` (consistent with alignment padding in `_nv052695rm` copies at `_nv020771rm` `0x1a87e2..0x1a87f4` and `_nv020773rm` `0x1abe43..0x1abe56`), which nvdriver zero-fills. Stock also sends low-queue `PERF LOAD` (`0x13/0x02`, `_nv050799rm` `0x867605..0x867641`) to compute the voltage/frequency points. `_nv020035rm` configures the class-5 `CLK_VF_POINT` status window (`0x1af59c..0x1af5b2`). At teardown, `_nv015016rm` passes `bLoad=0` to `_nv050799rm` (`0x8746c0..0x8746c5`).
- **nvdriver**: Without a startup voltage raise, `runtime_pmu_volt_load_for_power` runs only when `v100_power_balance=1` (default off; starts that raise voltage still load VOLT groups unconditionally). After the VOLT setup attempt, `runtime_pmu_clk_load_groups` uploads `UNIT_CLK` classes 1..=5 only when `v100_power_balance=1` and omits class 6 (`FreqController`, unused by PMGR power balancing). With the same option enabled, `PERF LOAD` requires clean power/VFE, THERM, VOLT and CLK setup. The five VOLT commands are `VOLT_DEVICE`, `VOLT_RAIL` twice, `VOLT_POLICY` and `VOLT_LOAD`. Without `VOLT_RAIL`, the PMU can halt at `0x204b1`. Only a clean `PERF LOAD` reply allows the class-5 readback, and only a valid curve marks the step complete. Teardown omits the PERF unload RPC after LOAD, including when a failed curve check leaves `perf_loaded=false`.
- **Why**: Default starts skip optional VOLT, CLK and PERF groundwork while fault rules and PMGR LOAD are staged. Unanswered VOLT or CLK setup can still block power reads (SD-186). PERF LOAD and class-5 status use the high queue so an unretired startup slot cannot pin the monitor ring. SD-187's monitor guard excludes only those two cancellations. Queue, sequence, command memory and any VF window stay reserved until ordinary retirement or confirmed teardown (SD-107).
- **Stock's likely reason**: guess: stock runs the PMU's VF/AVFS and power-balancing stack during PMU init and treats a VOLT/CLK init failure as fatal to GPU init.
- **Suspect it when**: With `v100_power_balance=0`, no-raise starts omit stage 27 step 1 (`volt_groups_loaded` stays `None`), and all starts omit stage 27 steps 2 and 3. `clk_groups_loaded` and `perf_loaded` stay false, so the PMU has no uploaded clock groups or evaluated curve for power balancing. After an acknowledged PERF load, no `bLoad=0` appears before PMU detach.
- **Code**: `src/nvidia/kernel/pmu_bringup.rs` (`runtime_startup_pmu_volt_and_pmgr`, `runtime_pmu_volt_load_for_power`, `runtime_pmu_clk_load_groups`, `runtime_pmu_perf_load`, comment `stock divergence SD-219`), `kernel-open/nvidia/gpu_owner.c` (`v100_power_balance`).
- **Clock notices**: Stock `_nv015019rm` (`0x867270`) queries current clocks and rank, submits 212 bytes with flags 3, and can try again after an error. With `v100_power_balance=1`, nvdriver sends after clean PERF and V/F setup and the startup clock changes, then when the GPC request changes. Its clock steps stay in P0. DISP comes from the P0 row. HUB/PWR (540 MHz) and PCIe Gen3 match three captured P0 tables. HOST uses the reported 571 MHz because those ROM rows lack HOST. Falcon can halt on zero (`0x20628`).
- **Notice timing**: Startup and the first change log as stage 27 step 4. A synchronous reply (flags 0) has 300 ms. The due fan poll goes first, and a short tick defers the notice within the 4 s deadline. A zero local sample leaves the notice pending. A refusal or failed RPC is logged and ends notices for the session. An unanswered RPC remains subject to SD-186.
- **Status**: Open.

### SD-54 — GV100 PMGR encoder admission and host routing state

- **Stock**: The 580.178.04 `nv-kernel.o_binary` builds the I²C host group in `_nv060134rm` and `_nv015177rm` selects eligible slots for PMU upload. The SET callbacks `_nv015175rm` and `_nv015176rm` use configured OBJI2C routing, speed flags and registry overrides. `_nv000252rm` dispatches PWR_DEVICE table layouts v1, v2 and v3. The v2 parser `_nv013043rm` accepts additional row descriptors and sensor classes, including translated I²C types `0x30` and `0x4c`. `_nv051512rm` checks the effective PMU subclass capability. `_nv059375rm` resolves the INA3221 selector through the configured GPIO domains, including event `0x800` and dynamically installed routes.
- **nvdriver**: The optional GV100 upload uses the default CCB 4.1 I²C configuration and primary DCB 4.1 GPIO event routes. It uses the initialized GV100 sensor feature bytes when the PMU transport is ready. The sensor encoder handles v2 descriptors of 13–44 bytes for I²C types `0x4b` and `0x4e` and the internal BA1XHW type `0x09`. Other layouts and classes, malformed tables, and conflicting direct GPIO rows fail the whole-upload preflight before any SET.
- **Why**: The GV100 host and Falcon disassembly and the matched stock captures qualify these layouts and routing inputs. Applying the legacy INA fallback to an unverified format can install a sensor with the wrong I²C binding or shunt encoding.
- **Stock's likely reason**: Guess: Stock reuses peripheral routing and feature state across the RM subsystems that serialize board objects.
- **Suspect it when**: PMU power replay refuses an otherwise valid VBIOS at class `0x2a` or `0x27`, or a board using I²C registry overrides, non-primary GPIO domains or dynamic events has different SET metadata. Three matched default stock sessions cover both complete payloads.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`i2c_pmu_port`, `pwr_sensor_gpio_event`, `pwr_sensor`) and `src/nvidia/kernel/pmu_bringup.rs` (`pmu_upload_groups_sequence`).
- **Status**: Open.

---

### SD-67: the GV100 memory idle counter also counts PCIe activity

- **Stock:** the memory counter has mask `0x80` (FB) in a V100 trace of stock (`0x10a544`).
- **nvdriver:** the mask was `0x20000080`. Bit 29 is PCIe activity.
- **Why:** the same counter must be zero before an HBM PLL write. A PCIe transfer can reach the memory, so the wider
  mask is the safer one until a V100 test shows that `0x80` is sufficient.
- **Stock's likely reason:** guess: stock uses this counter for the memory clock policy only.
- **Suspect it when:** `utilization.memory` is higher than with stock during PCIe transfers.
- **Code:** `src/nvidia/src/gpu/pmu_pmgr.rs` (`IDLE_MASK_FB`).
- **Status:** **Closed** by the commit that sets the mask to stock's `0x80`. Stock gives its memory counter the memory
  flag alone (`_nv050822rm`), which becomes `0x80` (`_nv050376rm`). On two Quadro GV100 and a Tesla V100 PCIe, bit 7
  alone counted 0 to 160 a second on an idle card and 5.6 to 14.6 million during copies from the host, so it does see a
  PCIe transfer that reaches the memory. Bit 29 counted about 500,000 a second on an idle card, probably from the
  driver's own register accesses: 64 reads added about 2,000. With it the counter never read zero, so no HBM PLL write
  passed its check, not even the step down after a double-bit error. CPU access through BAR1 counts as well. The
  highest reading in 2.2 seconds was 6 to 15 with an idle mapping, and 10.7 to 16.2 million while a program wrote and
  read through it. The driver clears the counter every second, so that is the traffic of at most one second.

### SD-188: 0x20808542 gives the event mask only, no event records

- **Stock:** 580.178.04 `_nv058650rm` asks the PMU for its thermal event records, and puts in the reply the mask of
  the supported events and 16 bytes for each of them.
- **nvdriver:** gives the mask, and zeros for the records. On Maxwell, Pascal, and GV100 the mask comes from
  `NV_THERM_USE_A` (`pre_gsp_thermal_events`), matching stock's chip-specific HAL mapping and PMU bit-9 flag.
  When `NV_THERM_USE_A` is unread, Pascal falls back to `0x004c3406` (observed on Tesla P100 and Tesla P4) and
  GV100/other GPUs fall back to `0x00cc3404`.
- **Why:** nvdriver does not ask the PMU for thermal events. A recording of stock on a GTX 750 Ti and Tesla P4 has
  zeros in every record.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** NVML reports no thermal slowdown time on a GPU that was throttled, or `NV_THERM_USE_A` could
  not be read so the architecture fallback mask was used instead of the board's live mask.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`thermal_event_stats`, comment `stock divergence SD-188`).
- **Status:** open.

### SD-192: all runlists of a GV100 are paused for a memory clock step, and the pause is read back

- **Stock:** we know of no memory clock step at run time on a GV100 in 580.178.04, so there is nothing to compare the
  step with. Where stock pauses runlists to serve an MMU fault (`_nv028221rm`), it leaves out the runlist of the
  faulting engine, takes back the bit of each engine that does not hold the faulted channel, and does not read `0x2630`
  back. Afterwards it writes the whole saved word (`_nv028122rm`).
- **nvdriver:** sets the bit of every runlist in the card's device table and goes on only if all of them read back as
  set. Afterwards it clears only the bits that it set itself.
- **Why:** the memory PLL is written next, and no runlist may start work on a clock that is changing. Other parts of
  the driver hold bits in the same register.
- **Stock's likely reason:** guess: after a fault it only has to keep the faulted channel from running again.
- **Suspect it when:** a memory clock step is never applied and `0x2630` does not read back as written, or work stands
  still after a step (note `504d001d`).
- **What the pause does not cover:** CPU access through a BAR1 mapping, which uses no runlist. A requested step waits
  for a second without memory traffic, so a busy mapping holds it off: with one, a Quadro GV100 and a Tesla V100 PCIe
  took none of four requested steps within 12 seconds. For a step down after a double-bit error, the worker clears the
  counters after the pause and waits 0.1 ms only if it had to quiesce the engines actively. An already idle tick skips
  that reset and wait. On the Tesla the step came about 2 seconds after the load that made the
  errors had started, with the mapping busy. 48 words read through the mapping in that second were wrong, and none
  later. The run cannot tell whether the unstable clock or the step made them, or why the look at the counters found
  no traffic: a gap in it, or a counter that missed it. An access that starts between that look and the PLL write is
  not held off by anything.
- **Read in the code, not shown by a run:** the worker thread holds the lock of the RM API node during the step, so no
  RM call of a program runs beside it. A mapping that is counted in every look would hold off the step down as well,
  second after second, while the memory goes on making errors. The pause leaves alone `0x1620` and bit 0 of `0x26f0`.
  The PMU clears bits of the first and that bit of the second when a script of its sequencer stops the memory, and sets
  them again when the script lets it go (stock's precharge script has both commands, SD-193). A Quadro with an active
  display was not tested.
- **Code:** `src/nvidia/src/gpu/hbm_clock.rs` (`pause_gv100_runlists`), `src/nvidia/kernel/pmu_bringup.rs`
  (`restore_hbm_pfifo_sched`). **Status:** open.

### SD-322: GV100 fault handling requests preemption with graphics last

- **Stock:** 580.178.04 uses `0x2630` in `_nv028277rm` at `0x54e698` and `0x2638` in
  `_nv028063rm` at `0x5438c3`. These sites establish the individual operations only.
- **nvdriver:** After pausing scheduling, request preemption in descending runlist order.
  Later ticks retry failed writes and preempt newly paused lists. A successful write
  does not establish that the engine is idle.
- **Why:** The helper must work when the PMU cannot respond.
- **Stock's likely reason:** Unknown. The two sites do not establish stock's fault policy.
- **Suspect it when:** Graphics stays busy after a fault despite scheduling being disabled.
- **Code:** `src/nvidia/src/gpu/fault_stop.rs` (`stop_runlists`).
- **Status:** Open. Tested with simulated registers only.

### SD-323: An OS descriptor of user I/O memory is refused with NOT_SUPPORTED

- **Stock:** `RmCreateOsDescriptor` (620.85.02 `escape.c:165-179`) asks `os_lookup_user_io_memory`
  (`os-mlock.c:165-215`) when `os_lock_user_pages` cannot pin the range. A range in one `VM_IO` or `VM_PFNMAP`
  mapping whose PFNs are contiguous and have no `struct page` becomes an `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR` of
  type `NVOS32_DESCRIPTOR_TYPE_OS_IO_MEMORY`; any other range is refused with `NV_ERR_INVALID_ADDRESS`.
- **nvdriver:** `NV_ESC_RM_ALLOC_MEMORY` asks the same VMA question before the node mutex is taken
  (`nv_rs_rmapi_os_lookup_user_io`). A range outside such a mapping gets stock's `NV_ERR_INVALID_ADDRESS`. A range in
  one is refused with `NV_ERR_NOT_SUPPORTED`, without following its PFNs, and no object is made.
- **Why:** This driver does not build objects over I/O memory of a process.
- **Stock's likely reason:** Guess: lets a process hand device memory it has mapped (another device's BAR) to the GPU.
- **Suspect it when:** `cudaHostRegister` with `cudaHostRegisterIoMemory`, or another OS-descriptor import of a
  device mapping, fails with `cudaErrorNotSupported` where stock succeeds.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_os_lookup_user_io`, its call in `nv_rs_rmapi_ioctl`),
  `src/nvidia/src/rmapi/node.rs` (`alloc_os_descriptor`), `src/nvidia/kernel/rmapi_memory.rs` (`lookup_user_io`).
- **Status:** Open.

### SD-74 — GV100 class 0x28 polling membership comes from the ROM

- **Stock**: 580.178.04 `nv-kernel.o_binary` `_nv051697rm` builds the mask by calling each installed channel's polling callback. For physical channels, `_nv015452rm` delegates to the installed device.
- **nvdriver**: Derives the mask from the ROM channel, sensor and DCB I²C tables, including physical INA3221 channels and the admitted aggregate channels. Without a sensor table, it retains the low-eight-slot topology fallback.
- **Why**: Initial SET encoding runs before live RM device state exists.
- **Stock's likely reason**: Guess: callbacks let each installed device declare how it is sampled.
- **Suspect it when**: Class 0x28's sampling mask differs on a board with different sensor routing.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`pwr_channel_poll_mask`).
- **Status**: Open. The full class 0x28 payload matches all three ROM-matched stock captures.

### SD-110 — A Maxwell or Pascal group preempt waits 4 s once, then 50 ms

- **Stock.** Waits up to 4 s (`OBJGPU+0x1e0c`) and services the pending interrupts meanwhile
  (see SD-96). On a Tesla M10 stock 580.196.07 ended a killed process with a grid of about 60 s
  after 4.6 s, and the die was usable again.
- **Ours.** Waits 4 s (`MAXWELL_PREEMPT_LIMIT_US`) when the client gives no timeout, and only reads
  `0x2634`. Once a group has used that up, each further default wait for it ends after 50 ms
  (`MAXWELL_PREEMPT_RETRY_US`), until it is seen gone. On Pascal the recovery after a GPU fault
  waits 50 ms from the start (`preempt_faulted_group`): it clears the fault only after this wait,
  and #2037 reports a GP107 on which a channel behind a fault was never preempted.
- **Why.** GM107 stops compute only between thread blocks. Pascal
  without CILP (nvdriver does not turn it on) stops a kernel between thread blocks only, so a long
  one also holds its group (#996: a GP100 and two GP102 boards). The teardown releases the group's
  memory after the wait, so a wait that ends early leaves the grid on freed memory. One teardown
  waits about a dozen times under the RM node lock, so a hung group may use the limit once.
  The end of the runtime preempts every group since the load, 50 ms each. After the first one that
  stays pending it goes on to the runlist preempt, because `0x2634` has one bit for all groups.
- **Stock's likely reason.** Guess: 4 s is the general GPU timeout.
- **Suspect it when.** RM calls of other GPUs stall for up to about 6 s after a process was killed,
  or `cuCtxCreate` fails after a grid of more than 4 s was killed. GM107 then resets the graphics
  engine (`rc_reset_gm107_gr`). GM108 and GM20x have no engine reset for that case yet. Pascal has the
  recovery (`rc_recover_preempt_timeout_pascal`), but its runtime graphics reset still returns `-95`.
- **Status.** Open.

### SD-5450: a GM107 group whose preempt ran out is taken off with an engine fault and a PGRAPH reset

- **Stock:** On a Tesla M10 stock 580.196.07 makes the die usable again after a killed process with a grid of
  about 60 s (see SD-110). The register writes it uses for that were not observed.
- **nvdriver:** Uses the order of nouveau's `nvkm_runl_rc`. It holds runlist 0, acknowledges a pending scheduling
  error (`0x2100` bit 8), faults the engine through `0x2a30`, resets PGRAPH, starts its Falcons again from the
  netlist of the start, clears `0x262c` and releases the runlist. This runs only when the group is on the
  graphics engine, and also when nvidia-uvm stops a channel. There it runs too when an MMU fault has stopped the
  engine (`0x262c` bit 0): the preempt is done at once then. GPUs are recovered one after the other.
- **Why:** The memory of the group goes away after the wait. A grid that still runs then faults, runlist 0 stays
  blocked in `0x262c`, and every later program on the die fails until a reset of the GPU.
- **Stock's likely reason:** Unknown, its sequence was not observed.
- **Suspect it when:** Programs that were killed on several GM107 dies at once take long to go away (about 32 s for
  eight dies, stock about 20 s), or an Xid 31 at address `0x0` comes with a killed program.
- **Code:** `src/nvidia/kernel/rmapi_engine.rs` (`rc_reset_gm107_gr`, `evict_ctx_checked`),
  `src/nvidia/kernel/adapter_start.rs` (`stock divergence SD-5450`).
- **Status:** Open.

### SD-210: a GV100's P-state and VPSTATE groups use what three boards showed for two header bytes and an unusable row

- **Stock**: 580.178.04 `nv-kernel.o_binary`. `_nv050917rm` fills header `+0xd` of the P-state group (PERF class 0x1c) with the row of the level kept at `group+0x1a4` (0x87f589, 0x87f5d8), or `0xff`, and `+0xe` with a size read from the voltage object (0x87f55b..0x87f579). `_nv013055rm` goes to the next row, without an object, for a VPSTATE row whose P-state byte is 0 (P15) or above `0x0f` (0x27ed11, 0x27ed1d). For the board match of VFE equation 4, `_nv037435rm` applies every BIT `i` token of version 0 to 2 from first to last: each replaces the build (0x262d29), and one of version 0 or 1 (0x262e1c) or of `0x40` bytes or less (0x263489, 0x2631c0) clears the names. One of version 2 with more than `0x8a` bytes brings its chip name from `+0x7f` (0x263318), not from `+0x30`.
- **nvdriver**: Sends the row of the lowest valid P-state in `+0xd` and 1 in `+0xe`. Such a VPSTATE row stays in the group's mask, with level 0. Both the board match and the PROM chip-SKU reader (`read_prom_chip_sku`, used for the reported part number) take the last such `i` token, as stock does, but always read the chip name at `+0x30`. They differ only for a token without all of its data (a null pointer, or an end past the image): the board match goes back to the one before it, the part number then has no chip SKU.
- **Why**: The level at `group+0x1a4` and the voltage object are live RM state that the encoder does not have. The values are those of stock's own SETs on two Quadro GV100 and one Tesla V100 PCIe. No GV100 ROM with such a row is known, and the `i` token of all three boards has `0x60` bytes.
- **Stock's likely reason**: Guess: the PMU is told the level the board is at when the group is sent.
- **Suspect it when**: The PMU answers the SET of class 0x1c or 0x1b with an error, or picks a wrong P-state, on a board whose ROM has other P-states than those three, or that is not in its lowest one when stock loads. VFE equation 4 or the reported chip SKU / part number differs from stock's on a board with a longer `i` token (`> 0x8a` bytes).
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`pstate`, `vpstate`, `drops_vfe_equation_4_offsets`), `src/nvidia/src/rmapi/nvml_ctrl.rs` (`read_prom_chip_sku`).
- **Status**: Open. Both groups are byte-identical to stock's on the three boards.

### SD-107 — GV100 VF status copy requires clean command retirement

- **Stock.** `_nv052433rm` reports a bad checksum or unexpected message number
  and can still finish the matched command. `_nv020035rm` describes the
  `0x50110`-byte VF status window, separate from `0x110` bytes of command scratch.
- **Ours.** The scoped VF status read requires successful retirement and a
  clean full caller reply before copying the window. An irregular matching
  reply leaves the window reserved for a clean late retirement. A failed
  retirement leaves it reserved until software teardown.
- **Why.** The host declines the copy while firmware ownership is unresolved.
- **Stock's likely reason.** Guess: one damaged frame should not stop the queue.
  `_nv013403rm` logs a wrong number or checksum, takes the next expected number
  from the received frame and reads on.
- **Suspect it when.** After an irregular VF status reply, another request is
  refused with `STATE_IN_USE`.
- **Status.** Active for class-5 status after a clean `PERF LOAD` (SD-219).
- **Code.** `src/nvidia/src/gpu/pmu_fbq.rs` (`Transport::receive`, comment
  `Stock divergences SD-36 and SD-107`).

### SD-262: on a GP100 the PMU firmware loads FECS and GPCCS and is asked for nothing else

- **Stock:** 580.178.04 has a PMU firmware for GP100 that loads FECS and GPCCS out of the protected region on request
  (seen on Tesla P100: the three requests below are enough). What else stock asks of it was not examined; that clocks,
  voltage, power and temperature are among it is an assumption. How stock releases the region is not known.
- **nvdriver:** `gp100_secure_boot` sends the same firmware three requests: the region, FECS, GPCCS. Then the firmware
  runs on without another one until `stop` resets the PMU. No register of the board's two voltage regulators is written.
  Both are read before the ACR runs and compared after every step and during every wait for the firmware or FECS; the
  caller does it with `check_in_use` while the card is in use. On a change the PMU is reset, the voltage is left as it
  is, and the session is marked `distrusted`, as after any other failure once the firmware ran. A register that does
  not read twice in a row stops the PMU too, but marks only `unreadable`, for this card alone; when the PMU cannot be
  reset then and the card still answers, `distrusted`. The region is released with `acr/ucode_unload.bin` and
  `acr/bl.bin` of linux-firmware's `nvidia/gp100`.
- **Why:** nothing here can check yet what this firmware does with a clock or voltage request, and a wrong voltage can
  damage the card. No unload image for GP100 is known in 580.178.04.
- **Stock's likely reason:** Guess: the firmware is there for power management, and loading the falcons is one more task.
- **Suspect it when:** a P100 is slower than with the stock driver or stays at one clock; `NV_PMC_ENABLE` bit 13 is off
  while graphics still runs; the bring-up notes have `4c47037c` (a voltage word changed), `4c47037d` (one did not
  read) or a nonzero `4c470360` (a step of the teardown failed; bit 3 means that the region is still protected and the
  stock driver cannot start the card).
- **Code:** `src/nvidia/src/gpu/gp100_secure_boot/firmware.rs` (`REQUESTS`), `src/nvidia/src/gpu/gp100_secure_boot/voltage.rs`
  (`check`), `src/nvidia/src/gpu/gp100_secure_boot.rs` (`stop`, `Session::distrusted`, `Session::voltage_changed`,
  `Session::unreadable`).
- **Status:** open. Nothing calls `gp100_secure_boot` yet.

### SD-193: how a script of the PMU's sequencer is sent, and when the memory's precharge time is set

- **Stock:** sets the precharge time of the three 16 GB Tesla V100 boards (`_nv045929rm`) with a script for the PMU's
  sequencer. It posts the script with a completion callback and waits with a limit of its own (`_nv016035rm`; it reads
  as 10 s, the wait loop was not followed). It compares whatever it read from `0x9a0290`. With a display object the
  script has more steps (`_nv056276rm`, `0xa488b8` to `0xa48abe`).
- **nvdriver:** sends the same words for a board without a display object, and waits for the answer with the limit of the
  PMU transport. `run_pmu_sequence` acquires `FixedSurface::SeqScript` before writing `0x0020_6f60` (a bare timeout or
  an irregular active reply keeps the staging buffer held until a clean late reply retires it or `shut_down()` runs; a
  failed retirement keeps it held until `shut_down()`) and requires a full, clean caller reply with zero `rpc[0x10]`
  and zero `timeoutStat` (`rpc[0x14..0x18]`). A failed read of `0x9a0290` sends nothing, and the step is left out when
  the start ends anyway. Board
  `0x1db2` gets the script without the display steps. The older NVLink script goes out with no variables, where stock
  reserves ten for every script (`_nv056273rm`). When the precharge time is not confirmed (the PMU answers with an
  error or not in time, or the time does not read back), nvdriver leaves the memory clock alone until the next start:
  `v100_hbm_ndiv` is ignored, an ECC error lowers nothing, and the teardown writes no clock. The kernel log says so.
- **Why:** nothing else can start before the script is through, so there is no use for a callback. The start of a GV100
  has no display object. The PMU answers only after the script has ended, and its stop waits for the memory without a
  limit. An error in a script halts the PMU, and nothing on that path lets the traffic go on. So after a missing answer
  the memory may still be stopped, and a change of its clock would come on top (read in the PMU's code, not seen on a
  card).
- **Stock's likely reason:** guess: with a head running, the memory may only stop between two of its fetches.
- **Suspect it when:** note `504d001f` appears at a start, the kernel log says "did not confirm the memory's precharge
  time", or a picture on a `0x1db2` board flickers once at the start. No `0x1db2` was tested.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`run_pmu_sequence`, `runtime_hbm_precharge`),
  `src/nvidia/src/gpu/pmu_fbq.rs` (`FixedSurface::SeqScript`), `src/nvidia/src/gpu/hbm_precharge.rs`. **Status:** open.

### SD-211: the PMU of a GV100 is asked for the speed fuse without a VFE load

- **Stock:** 580.178.04 sends the voltage/frequency equations (VFE) to the PMU, then a VFE load (unit 0x13,
  `_nv016464rm` `0x8b5580`), and then a status request for all variables (`_nv051041rm` `0x8b4710`). It keeps the
  answers. The PMU evaluates the equations.
- **nvdriver:** sends the variables and the same status request once, before any VFE load. It keeps only the speed fuse
  of the die and evaluates the VBIOS curve on the CPU. Without an answer the VBIOS default stands for the fuse, which
  is the slowest die. Boards that don't get the groups (those with an INA3221, unless `v100_pmu_power=1`) are not
  asked. The curve is only logged: no clock and no voltage depends on it. The PMU is asked only if it accepted every
  group with a complete and regular reply, and its answer counts by the same rule (SD-28). With
  `v100_power_balance=1`, the later PERF load depends on the setup checks in SD-219.
- **If the PMU halted at this request,** it would be gone for everything until the next start, not only for the
  curve. The driver treats that like any other halt of the PMU: it sends nothing more, so there are no voltage steps and
  no power readings, and a board with input limits gets the lowest cap (SD-186). The PMU's own fan loop would end too;
  what the fan does then was not tried. The PMU halts on this request if the group is missing or has a wrong type
  (`0x178c7`, `0x178ff`), so it goes out only after accepted groups. Two Quadro GV100 and a Tesla V100 PCIe answered it.
- **If the PMU ran on but never answered it,** the power readings would end as after any other request without an
  answer, such as one for a group or the voltage (SD-186). Reading on past it would not help: the low queue has 16
  elements, its tail stops at the unanswered one, and after 14 more requests it is full for the voltage too.
- **Why:** the CPU can't read the fuse (`0x214a8` answers with a bus error). The PMU reads it when it gets the
  variables (`0x1b7e1`). The fuse query needs no evaluation timer. The optional PERF load in SD-219 starts that timer.
- **Stock's likely reason:** guess: its PMU uses the variables all the time, and some of them change with the
  temperature.
- **Suspect it when:** stage 24 of the PMU power log has the VBIOS default as the fuse and stage 25 is missing; or the
  PMU stops after stage 4 with number 0x19.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`pmu_ask_vfe_vars`, `log_card_rail`), comment `stock divergence
  SD-211`. **Status:** open.

### SD-213: the PMU gets its sample rings on GV100, but nothing fills or reads them

- **Stock:** RM tells the PMU once per start where its two sample rings are (unit 0x04, function 0, `_nv052316rm`).
  The power policies write to ring 0 after PMGR LOAD. The performance monitor writes to ring 1. RM sets it up with
  unit 0x11, function 0 (`_nv052381rm`), right after that command, and sends function 2 (`_nv052383rm`) later from
  another place: in recorded starts it was the next command on two Quadro GV100 and came much later on a Tesla V100.
  RM reads the rings only when a client asks for samples (`_nv052317rm`, `_nv052318rm`).
- **nvdriver:** sends the same command, but only after the PMU has accepted all board-object groups for its power
  readings. Without those groups, after a refused one, or when the PMU refuses the command, the rings stay closed.
  When the answer does not come in time, their state is unknown: the PMU may still open them. Until it answers there
  are no power readings either, as after any other request without an answer (SD-211). The driver sends neither PMGR
  LOAD nor the commands of unit 0x11, so both rings stay empty, and no control reads them.
- **Why:** without the groups the PMU has no power policy that could write. No control of this driver
  takes a value from the rings.
- **Stock's likely reason:** guess: the rings give clients a history of samples without a request to the PMU for each.
- **Suspect it when:** a client gets no history of GPU load or power samples. Or the PMU halts at `0x2a03c` of its
  code after PMGR LOAD: then the rings were not open. Stage 26 of the power log has the status and the answer. A start
  without a stage 26 did not send the command.
- **Code:** `src/nvidia/src/gpu/pmu_sample_rings.rs`, `src/nvidia/kernel/pmu_bringup.rs` (`pmu_open_sample_rings`),
  comment `stock divergence SD-213`.
- **Status:** open.

### SD-5144: GP104 `acr_pre_init_locked_gp104` omits `OBJACR+0x118` (`_nv016737rm`) display-fuse and DPU BAR0 check

- **Stock:** 580.178.04 GP104 (`chip HAL 0x1f`) `OBJACR PreInitLocked` (`_nv016961rm`) calls
  `OBJACR+0x118` (`_nv016737rm`) between `OBJACR+0x108` (`_nv016734rm`) and `OBJACR+0x100`
  (`_nv016960rm`). `_nv016737rm` queries `OBJFUSE+0x150` (`_nv028946rm`, fuse `0xff00_003b` at
  `0x2_1c04`) as a display-presence gate, returning any non-OK fuse status before `+0x100`; when
  display is present it reads DPU BAR0 `0x627100` and conditionally sets `OBJACR+0x384`. On
  headless boards display is fused off and `+0x118` returns `NV_OK` without touching `OBJACR+0x384`.
- **nvdriver:** `acr_pre_init_locked_gp104` runs `OBJACR+0x108` (`gp104_acr_slot_108`), then
  `OBJACR+0x118` (`gp104_acr_slot_118`), then `OBJACR+0x100` (`acr_pre_init_locked`), in stock's
  order. The gate follows this tree's `OBJFUSE+0x150` query order: when Jtag+108 is set (GP104:
  yes) it reads the JTAG register (`0x13_73a0`) first and returns a failed JTAG read before the
  fuse query, then reads the display fuse (`0x2_1c04`); a read failure is returned before `+0x100`,
  as stock returns any non-OK fuse status there. With bit 0 set (display fused off, headless boards
  such as Tesla P4) it stops without a DPU read; with display present it reads DPU BAR0 `0x627100`
  and returns that word. The conditional `OBJACR+0x384` store is not modelled.
- **Why:** The gate's fuse and DPU reads are ordinary `RegisterIo` reads and are modelled. The
  `OBJACR+0x384` store's condition needs the body of `_nv016737rm`, which is not established in
  this tree, so the slot returns the DPU word the store would read from instead of guessing the
  condition. No LSFM producer reads `OBJACR+0x384`.
- **Stock's likely reason (guess):** `_nv016737rm` gates DPU/display-specific ACR state
  (`OBJACR+0x384`) on display-enabled GP104 SKUs before computing LSFM enable masks.
- **Suspect it when:** A display-capable GP104 board needs `OBJACR+0x384` for DPU/display ACR
  bootstrap or expects a fuse `0x2_1c04` failure to abort `OBJACR PreInitLocked` before `+0x100`.
- **Code:** `src/nvidia/src/gpu/lsfm_mask.rs` (`gp104_acr_slot_118`, `acr_pre_init_locked_gp104`,
  comment `stock divergence SD-5144`).
- **Status:** open. The `OBJACR+0x118` gate now matches stock (fuse read, non-OK status returned
  before `+0x100`, DPU BAR0 `0x627100` read when display is present, headless boards return
  `NV_OK` without a DPU read); only the conditional `OBJACR+0x384` store remains, pending an REA
  of `_nv016737rm`.

### SD-5333: `pmu_irq_service` fails closed on PRI faults and bus-loss in dispatch and queue re-check reads

- **Stock:** 580.178.04 `_nv052510rm` (called via `_nv052477rm` -> `_nv052485rm`, documented in the module header of
  `src/nvidia/src/gpu/pmu_irq_service.rs`) does not screen these BAR0 readbacks for PRI error or bus-loss words:
  `EXTERNAL_ERROR` (`0x10a16c`) is rewritten with bit 31 clear (`_nv052467rm`), any `MAILBOX0` (`0x10a094`) value other
  than `0xfeed_feed` invokes the message function (`_nv052479rm` -> `_nv052433rm`), and differing `MSGQ_HEAD` /
  `MSGQ_TAIL` values write `IRQSSET = 0x40` (`BIT_MESSAGE`).
- **nvdriver:** `dispatch_before_halt` checks `EXTERNAL_ERROR` and `MAILBOX0` with `bar0_poll::is_pri_fault_word`
  (`0xffff_ffff` or `0xbad0_0000..=0xbadf_ffff`) and returns `Err(stage::GPU_IS_LOST)` (`0xf`) before rewriting
  `EXTERNAL_ERROR`, clearing `MAILBOX0`, dispatching the message transport, or acknowledging `IRQSCLR`. After
  `IRQSCLR`, `service` checks `MSGQ_HEAD` and `MSGQ_TAIL` with `bar0_poll::is_pri_fault_word` and returns
  `Err(stage::GPU_IS_LOST)` without writing `IRQSSET = BIT_MESSAGE`.
- **Why:** Fails closed on BAR0 PRI faults and PCIe bus loss instead of writing back a masked fault word to
  `EXTERNAL_ERROR`, treating a fault word in `MAILBOX0` as a message trigger, or spuriously re-raising `BIT_MESSAGE`
  from mismatched fault words.
- **Stock's likely reason:** Guess: stock assumes MMIO reads inside the PMU interrupt service return live Falcon
  register values unless a higher-level GPU-loss or error path suppresses servicing first.
- **Suspect it when:** `pmu_irq_service::service` returns `Err(GPU_IS_LOST)` during `EXTERNAL_ERROR`, `MAILBOX0`, or
  post-ack queue re-check reads. On the queue re-check, `IRQSCLR` has already been written, so a transient fault word
  returns without re-raising `BIT_MESSAGE`; a message that arrived between the receive loop and that acknowledgment can
  stay queued until a later message raises the interrupt.
- **Code:** `src/nvidia/src/gpu/pmu_irq_service.rs` (`dispatch_before_halt`, `service`, comment
  `stock divergence SD-5333`).
- **Status:** open.

## GSP-RM events and RC

### SD-196 — No RC watchdog channel: GET_WATCHDOG_INFO never reports INITIALIZED or RUNNING

- **Stock**: The kernel side's KernelWatchdog sets up the RC watchdog (`kwdtWatchdogInit_IMPL`, 620.85.02 `src/nvidia/src/kernel/gpu/gr/kernel_watchdog.c:648-1424`): a channel and a notifier on the GPU, which the watchdog callback (`kernel_watchdog_callback.c`) checks each interval to find a GPU that has stopped making progress. Then it sets `WATCHDOG_FLAGS_INITIALIZED`. `NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO` (`0x20802209`, `subdeviceCtrlCmdRcGetWatchdogInfo_IMPL`, `kernel_watchdog_ctrl.c:30-75`) reports INITIALIZED (4), DISABLED (1), PAUSED (8), and RUNNING (2) while it is initialized, not disabled or paused and the GPU is at full power. The RM control sweep on a GA102 with the watchdog disabled got 5 (INITIALIZED | DISABLED).
- **nvdriver**: Keeps the enable, disable and soft-disable request counts and the DISABLED flag (`kernel_rc::change_state`, controls `0x2080220a`–`0x2080220c`, `0x20802210`), but sets up no watchdog channel and never sets the initialized flag. `0x20802209` reports DISABLED or nothing: 1 where stock reports 5, and 0 where stock reports 6 (INITIALIZED | RUNNING).
- **Why**: Reporting INITIALIZED or RUNNING would claim a hang detector that does not exist. The watchdog channel is a GR/CE channel with its own pushbuffer, notifier and timer callback, and nvdriver has none of them.
- **Stock's likely reason**: Stock's watchdog detects a GPU that stopped making progress when no channel reports an error (the watchdog's RC). Guess: it predates GSP-RM's own hang detection and is kept for display and older chips.
- **Suspect it when**: A tool reads `0x20802209` and treats a missing INITIALIZED bit as a fault, or a GPU hang that stock would have reported through the watchdog's RC goes unreported.
- **Code**: `src/nvidia/src/rmapi/gpu.rs` (`CMD_RC_GET_WATCHDOG_INFO`, comment `stock divergence SD-196`); `src/nvidia/src/rmapi/providers/kernel_rc.rs`.
- **Status**: Open.

### SD-32 — A busy error notifier holds the GPU's later RC records

- **Stock**: 580.178.04 / 615.71.09 `_kgspRpcRCTriggered` (`src/nvidia/src/kernel/gpu/gsp/kernel_gsp.c`) handles an `RC_TRIGGERED` when the message arrives: the channel lookup, the error notifier (CPU-RM writes it from 615.71.09, `krcErrorSetNotifier`), the client notifications and `gpuNotifySubDeviceEvent` run in one go, in message order. There is no "busy" outcome: the write goes to memory CPU-RM has mapped.
- **nvdriver**: The CPU-RM half runs in the event pass over a per-GPU queue (`write_rc_notifiers`, oldest first). When a notifier write finds the memory busy (an overlapping DMA unmap, `nv_rs_rmapi_os_kernel_write`), the record stays at the head with its progress, and the pass returns: the later records of the GPU wait, including those of other channels and clients whose backing is ready, and so do their client and subdevice notifications. The Xid lines wait a bounded time (`RcXidHold`), then print.
- **Why**: One order for every record. Letting a later record pass the busy head would deliver subdevice notifications out of fault order and could hand a SINGLE action to the later fault instead of the waiting one; per-channel ordering alone would not prevent that. The wait ends with the unmap that made the memory busy.
- **Stock's likely reason**: Stock has nothing to wait for: its notifier memory is mapped for CPU-RM, so the write cannot be refused.
- **Suspect it when**: A client's RC notification (error notifier, error context DMA event, `NV2080_NOTIFIERS_RC_ERROR` on a subdevice) arrives late, after another client's channel faulted while a DMA unmap of its notifier memory was in progress; when the wait outlasts the Xid hold, the trace shows `RC: error notifier still busy, Xid lines no longer wait for it`.
- **Code**: `src/nvidia/kernel/gsp_route.rs` (`write_rc_notifiers`), `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_dma_map_copy_back_locked`).
- **Status**: **Closed** by the commit that copies the device's data back before a DMA unmap leaves the lock. The memory
  was busy because `dma_unmap_*` runs without `nv_rs_rmapi_alloc_lock` and copies the device's data back into the pages
  when they are bounced or the device is not cache-coherent; that copy would have undone a write made meanwhile. The
  copy now comes first, under the lock, and the unmap copies nothing. A kernel write, read or compare-and-swap is
  therefore made at once while an unmap is in flight, and what it wrote stays, as in stock: every record is handled in
  one go when its turn comes, and the Xid lines follow without a hold. Only a new DMA map of the pages still waits for
  the unmap.

### SD-118 — The RC error list stays empty on a GPU without GSP-RM

- **Stock**: 580.178.04 keeps one list of RC errors and GPU dumps for the whole system (`_nv029075rm+0x228`: count at `+0x70`, list at `+0x78`). `NV2080_CTRL_CMD_RC_GET_ERROR_COUNT` (`0x20802205`, `_nv058613rm`) returns the count and `NV2080_CTRL_CMD_RC_GET_ERROR_V2` (`0x20802213`, `_nv058614rm`) one record. On a GPU with GSP-RM both are sent to GSP-RM.
- **nvdriver**: Prints the Xid and keeps no record. Without GSP-RM the count is always 0, and every record is absent (`outputRecordSize` 0): stock's answers before the first error. With GSP-RM both go to GSP-RM and its status is the answer, as in stock; a request that did not reach GSP-RM gets an error, never an empty list. A client that has only the MIG monitor capability is refused unless GSP-RM says that MIG is on; stock also needs a GPU instance. On the older GSP-RM route (`gsp_bringup.rs`) the MIG state is not known, so such a client is always refused. That route waits for a reply of full size: a shorter one gives `TIMEOUT`, also when it carries a refusal. There is no proof that GSP-RM sends such a short refusal.
- **Why**: A record is an NVIDIA crash dump message (`RmPrbErrorInfo_V2`), which nvdriver does not build. A count above 0 without a readable record would be worse for a client than 0.
- **Stock's likely reason**: Guess: the list is for NVIDIA's bug report tools.
- **Suspect it when**: The kernel log has an Xid of a channel error, and a tool that reads these two controls reports no error. Or a MIG monitoring tool that is not an administrator gets `INSUFFICIENT_PERMISSIONS`.
- **Code**: `src/nvidia/src/rmapi/gpu.rs` (`CMD_RC_GET_ERROR_COUNT`, comment `stock divergence SD-118`); `src/nvidia/kernel/gsp_route.rs` (`mig_is_on`); `src/nvidia/src/rmapi/node.rs` (`refuses_rc_error_info`).
- **Status**: Open.

### SD-195 — The GPU recovery action is taken from GSP-RM's recovery events only

- **Stock**: The kernel side keeps `currentRecoveryAction` (`gpuGetRecoveryAction_IMPL`, 620.85.02 `gpu.c:7478-7490`), the answer of `NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION` (`0x208001b2`, flags 0x108, answered by CPU-RM). `_gpuRefreshRecoveryActionInLock` (580.178.04 `gpu.c:6976-7050`, 620.85.02 `gpu.c:7501-7610`) recomputes it whenever a recovery input changes: the reboot and bus-reset properties that GSP-RM's `RECOVERY_ACTION` events set (`_kgspRpcGspEventRecoveryAction`, 580.178.04 `kernel_gsp.c:1730-1761`); the GPU's connection state; the PBUS reset scratch bits (`gpuIsDeviceMarkedForReset`, `gpuIsDeviceMarkedForDrainAndReset`: `NV_PBUS_SW_SCRATCH30`, which survive a driver reload until the GPU is reset); 620's fabric memory state (RECOVER_IMEX_DOMAIN) and Blackwell's coupled reset. When the action changes after the first computation, it logs Xid 154 and raises `NV2080_NOTIFIERS_GPU_RECOVERY_ACTION`.
- **nvdriver**: On a GSP-RM GPU (GA10x route) the kernel side answers `0x208001b2` from the flags of GSP-RM's recovery events alone (`RecoveryFlags::action`): SYSTEM_REBOOT, OS/NODE_REBOOT, BUS_RESET, DRAIN_P2P or NONE, in stock's order. It does not read the scratch bits or the connection state, so it never reports GPU_RESET (1) or DRAIN_AND_RESET (4), and it never reports RECOVER_IMEX_DOMAIN (5). It logs no Xid 154 and raises no event when the action changes. The flags are per GPU, where stock's SYS_* properties are system-wide.
- **Why**: Before, the control went to GSP-RM, which answered OK without writing the reply. The event flags were already kept; the scratch-bit marking and Xid 154 belong to RC paths nvdriver does not have.
- **Stock's likely reason**: Not applicable (stock owns all the inputs).
- **Suspect it when**: `nvidia-smi -q` shows recovery action "None" on a GPU that stock (or the previous driver load) marked for reset or for drain-and-reset, a monitoring tool waits for a recovery-action event or an Xid 154 that never comes, or a system-wide reboot request on one GPU is not reported on the others.
- **Code**: `src/nvidia/src/gpu/gsp_event.rs` (`RecoveryFlags::action`, comment `stock divergence SD-195`); `src/nvidia/kernel/ga10x_gsp.rs` (`recovery_action`); `src/nvidia/kernel/gsp_route.rs` (`0x2080_01b2`).
- **Status**: Open.

### SD-4349: fast non-stall OS event posting keeps using the previous snapshot table during `RM_ALLOC` and `RM_FREE`

- **Stock:** 580.178.04 `src/nvidia/src/kernel/rmapi/event_notification.c:239-245,258-273,292-306`
  (`_gpuEngineEventNotificationInsert` and siblings) inserts, removes, and traverses individual engine-event
  listeners under the engine list's own spinlock, so each newly added or removed listener becomes visible on
  that exact list operation without a batch snapshot window.
- **nvdriver:** `nv_rs_rmapi_nonstall_fast_invalidate(false)` keeps `nv_rs_fast_nonstall_ready = true` while
  `RM_ALLOC` / `RM_FREE` mutate Rust event state under `nv_rs_rmapi_lock` and sets `nv_rs_fast_nonstall_has_async = true`
  until `nv_rs_rmapi_nonstall_fast_sync` publishes the replacement snapshot (only teardown passes `off = true`).
  Hardirqs therefore keep posting OS-event files from the previous snapshot across that window: a newly
  registered OS listener can miss a concurrent hardirq post until `sync_fast_nonstall_table` finishes (the
  forced IRQ thread services kernel callbacks and async waiters, and the ready path sets no unposted bit for
  general OS-notification replay), and a retiring listener can continue to be selected and posted (data-less)
  on each hardirq until replacement or release-time purge (`nv_rs_rmapi_release` purges under the spinlock
  before `kfree_rcu`; the file pending bit coalesces only unconsumed wakeups, not repeated consumed wakeups).
- **Why:** disabling the snapshot table for the entire duration of `RM_ALLOC` / `RM_FREE` stalled unrelated
  processes' engine-event wakeups behind long allocations (e.g. ~70 ms 4 GiB VRAM zeroing, collapsing a
  concurrent Vulkan program from ~20,000 to 800 submissions/s on RTX 4090).
- **Stock's likely reason:** stock maintains a live spinlock-protected linked list rather than a
  Rust-owned table mirrored into a C hardirq snapshot.
- **Suspect it when:** a brand-new OS non-stall event misses an interrupt that arrived before its `RM_ALLOC`
  returned, or a recently freed non-stall event on a still-open fd receives spurious data-less wakeups before
  its `RM_FREE` finishes.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_nonstall_fast_invalidate`,
  `nv_rs_rmapi_fast_post_nonstall`, comment `stock divergence SD-4349`), `src/nvidia/kernel/gsp_route.rs`
  (`invalidate_fast_nonstall_table`, `stop_fast_nonstall_table`, `nv_rs_gpu_events`).
- **Status:** open.

---

### SD-5344: `end_programs` ends the GPU work of every program on request

- **Stock:** sends `NV0080_CTRL_CMD_INTERNAL_FIFO_RC_AND_PERMANENTLY_DISABLE_CHANNELS` (`0x00802008`) only for clients
  that imported memory over IMEX (620.85.02 `imex_session_api.c`). It also bars such a client from new allocations (`bActive`), and does not check
  whether the channels stopped.
- **nvdriver:** root can write 1 to `/sys/kernel/debug/nvidia_rs/<bdf>/end_programs`. The same control then goes out for
  every client with a channel except the display module's. The write returns `ETIMEDOUT` when a channel has not ended
  1 s after GSP-RM's answer. The status is known on Turing and GA10x only; elsewhere the log counts the channels that
  were not checked. The RM API node's lock is held throughout, so no channel is made or freed meanwhile.
  The clients stay active: a program may make new channels afterwards.
- **Why:** a step between the recovery of one channel and a reset of the whole GPU, for work that hangs while GSP-RM
  still answers. GSP-RM answers success also when a channel did not stop.
- **Stock's likely reason:** guess: stock resets the GPU when the recovery of a channel is not enough.
- **Suspect it when:** all programs, the compositor included, lose their context at once with Xid 45, and the log has
  `ended the programs' GPU work`. Nothing in the driver does this by itself.
- **Code:** `src/nvidia/kernel/ga10x_objects.rs` (`end_clients`), `kernel-open/nvidia/gsp_log_adapter.c`.
- **Evidence:** `reports/gsp-end-programs-rea`.
- **Status:** open.

## Clocks and P0 Restore

### SD-281: the clock-domain info of GV100 and Tesla P4/P40 names no voltage/frequency points

- **Stock:** `0x20809029` gives two indices per clock domain into a list of voltage/frequency points. `_nv019506rm` sets
  both to `0xff` (`0x18e813`), `_nv012322rm` replaces them when points are linked (`0x18e0b0` to `0x18e195`), and
  `_nv012317rm` puts them into the reply (`0x18eea8`). On a Tesla P4 (`GP104`) stock `580.178.04` reports `GPC2CLK`
  (`0x1000`, `clkWhich=1`, indices `0x00..=0x4f`) and `MCLK` (`0x10`, `clkWhich=4`, indices `0x50..=0x51`) with
  `[0, 0]` delta bounds.
- **nvdriver:** both indices are always `0xff`.
- **Why:** nvdriver has no such list for GV100 or Tesla P4/P40 (`0x2080902b`), and NVML's clock-offset calls do not
  read the indices (`libnvidia-ml.so.580.178.04`, `0x104478` to `0x1044d1` and `0x105257` to `0x105305`).
- **Stock's likely reason:** guess: with them a caller can look up a domain's voltage/frequency curve.
- **Suspect it when:** a program that sends `0x20809029` itself finds no voltage/frequency points for a clock on a GV100
  or Tesla P4/P40 where stock names some.
- **Code:** `src/nvidia/src/gpu/gsp_clk_offset.rs` (`pre_gsp_clk_domains_info`).
- **Status:** open.

### SD-4875: Pascal Tesla P4/P40 `0x2080a0a9` reports `0` µV for per-P-state `logicalVoltageuV`

- **Stock:** 580.178.04 `_nv015060rm` (`pstateBoardObjGetControl_30`, `0x8a4120..0x8a42d5`) fills each present voltage rail entry at `slot_base + 0x10 + rail * 0x24` (`type = 2` at `+0x00`, `0` at `+0x01`, `voltOffsetuV` at `+0x0c`) and computes `logicalVoltageuV` at `+0x04` (`slot_base + 0x14 + rail * 0x24`) as the maximum over fixed-in-P-state programmable clock domains (filtered by `_nv015052rm`) of `_nv049911rm` -> `CLK_DOMAIN_30::freqToVolt` (`_nv012471rm`/`_nv012472rm`), which queries PMU-evaluated VFE/VF curve tables.
- **nvdriver:** `perf_pstates_control_tesla` matches the exact PSTATES 3.0 layout (`+0x00` `[3, 3]`, `+0x10 + rail * 0x24` rail entries with `type = 2`, `+0x11 = 0`, `+0x1c = 0`, and `+0x98..+0x127` 9 clock rows) but writes `0` µV to `logicalVoltageuV` (`+0x14 + rail * 0x24`).
- **Why:** The static VBIOS-backed query path has no live PMU `CLK_VF_POINT` / VFE equation evaluation on Pascal yet.
- **Stock's likely reason:** Guess: RM exposes the live V/F-derived rail voltage floor alongside the editable voltage offset in `NV2080_CTRL_PERF_PSTATE_CONTROL_30`.
- **Suspect it when:** a caller inspects `pstates[slot].data.v30.voltEntries[rail].logicalVoltageuV` (`slot_base + 0x14` for rail 0 on P40/P4, and `slot_base + 0x38` for rail 1 on P4 where `rail_mask == 3`) in `0x2080a0a9` and sees `0` instead of the die-specific P8/P0 µV value.
- **Code:** `perf_pstates_control_tesla` in `src/nvidia/src/rmapi/nvml_ctrl.rs` (`stock divergence SD-4875`).
- **Status:** open.

### SD-286: 620 userspace on GSP-RM 580 reads a clock's target as its actual clock

- **Stock:** GSP-RM writes RUSD's `clkPublicDomainInfos` (the CPU-RM never does). In 620.85.02 each of the four
  domains (graphics, memory, video, SM) is `{ targetClkMHz, actualClkKHz }` (620.85.02 `cl00de.h:110-118`, section at
  `:437`); in 580.178.04 it is `{ targetClkMHz }` only (580.178.04 `cl00de.h:133-140`, `:378`). NVML reads its current
  clocks (`nvmlDeviceGetClockInfo`, `nvmlDeviceGetClock` current) from that section before any control:
  `libnvidia-ml.so.620.85.02` answers `actualClkKHz / 1000` (`0xf8130`, read at `0xf81c3`, pick at `0xf81e7`-`0xf8353`),
  `libnvidia-ml.so.580.178.04` answers `targetClkMHz` itself (`0xe7b30`). When the section is unpublished, or the 620
  value is `0xffffffff`, NVML asks `CLK_GET_INFO_V2` (`0x2080_9004`) for the domain's measured `actualFreq` instead
  (`0x128130` falls back to `0x11efe0`). Stock 620.85.02 on an RTX 3090 at P8: graphics and SM 210 MHz.
- **nvdriver:** in 580 mode for 620 userspace (`ga10x_gsp=1 driver_version=620.85.02`) the 620-layout shadow gets
  GSP-RM 580's section widened: `targetClkMHz` copied, `actualClkKHz` = `targetClkMHz * 1000`, and `0xffffffff` (the
  reader then asks the control, as before) for a target of 0 or `0xffffffff`. Before, the section stayed unpublished,
  NVML asked `CLK_GET_INFO_V2`, whose GPCCLK `actualFreq` from GSP-RM 580 reads 0 on an idle GA102 at P8 (inferred from
  nvidia-smi's 0 MHz graphics and SM clocks there; the reply itself was not captured), where stock shows 210.
- **Why:** GSP-RM 580 does not provide the actual clock; its target is what stock 580 userspace reports on the same
  firmware, and it is the stock mechanism (a RUSD read) with the only value the firmware has.
- **Stock's likely reason:** not stated; the 620 `actualClkKHz` is presumably GSP-RM 620's measured or effective clock.
- **Suspect it when:** under 620 userspace on the 580 firmware a current clock differs a little from stock 620 under
  load (a target where stock shows a measured value), a current clock reads 0 because GSP-RM 580 published a target
  of 0 for a domain it does clock, or a current clock stays fixed while the GPU's clock moves (GSP-RM 580 stopped
  updating the section; NVML 620 does not fall back while the section stays published).
- **Code:** `src/nvidia/src/rmapi/rusd.rs` (`refresh_shadow`, `clk_public_domain_620`), comment `stock divergence
  SD-286`.
- **Status:** open.

### SD-287: GET_SURFACE_PHYS_ATTR refuses a `memOffset` past the end of the memory

- **Stock:** `memCtrlCmdGetSurfacePhysAttrLvm_IMPL` -> `memdescFillMemdescForPhysAttr` (620.85.02 `mem_ctrl.c:278`,
  `mem_desc.c`) checks no range: `memdescGetPhysAddr(pMemDesc, AT_GPU, memOffset)` on a contiguous descriptor answers
  base + offset and `contigSegmentSize` wraps below zero; on a discontiguous one it indexes past the page array.
- **nvdriver:** `memOffset >= Memory::Length` answers `NV_ERR_INVALID_OFFSET` (0x37) and writes nothing.
- **Why:** the address would be another allocation's, or a read out of bounds; no caller relies on it (nvidia-modeset
  620.85.02 passes `memOffset = 0`).
- **Stock's likely reason:** its callers are trusted kernel clients that ask for offset 0.
- **Suspect it when:** a client gets 0x37 from `0x0041_0103` where stock answered (garbage) with NV_OK.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`surface_phys_attr`), comment `stock divergence SD-287`.
- **Status:** open.

### SD-43 — Final post-Phase-3 `LDIV_0/1` and settled `VID0_PWM_0/1` readback in `restore_gv100_p0`

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`SHA256 5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`: `_nv050280rm` `0x894ed0`, `_nv050287rm` `0x8f1d80`, `_nv014808rm` `0x894980`, `_nv059253rm` `0xa8a130`). In the inspected RM change/voltage paths, stock delegates runtime clock and voltage transitions to its P-state sequencer and PMU RPCs and does not perform a post-NAFLL-ramp BAR0 re-read of `LDIV_0`/`LDIV_1` (`0x1371d0`/`0x1371d8`) and settled `VID0_PWM_0`/`VID0_PWM_1` (`0x20340`/`0x20344`, `bDone = (~VID0_PWM_1) >> 31`) to gate release of a retained open-loop teardown baseline (uninspected firmware/teardown paths are not claimed absent).
- **nvdriver**: At the final verdict of `restore_gv100_p0` (after Phase 3 NAFLL confirmation, including no-ramp restores), nvdriver re-reads `LDIV_0`, `LDIV_1`, `VID0_PWM_1`, and `VID0_PWM_0` and requires both saved/live LDIVs to be non-fault and matched, both saved `VID0_PWM_0/1` words to be non-fault, and live `VID0_PWM_0/1` to be non-fault, settled (live `VID_PWM_TRIGGER` clear), and matched against `saved.vid_pwm0/1` on `[11:0]` (preserving `write_vid_pwm`'s low-12 target comparison so a saved trigger bit captured transiently in `snapshot_gv100_p0_baseline` does not permanently veto matching settled live readback) before returning `P0RestoreOutcome::Restored`. This checks sequential BAR0 register state at the verdict point only and does not prove physical VRM settlement or absence of in-flight asynchronous PMU mutations.
- **Why**: Prevents clearing a retained GV100 P0 teardown baseline when `LDIV_0`/`LDIV_1` or `VID0_PWM_0`/`VID0_PWM_1` faults, drifts, or becomes pending (`VID_PWM_TRIGGER`) after Phase 2 or during/after Phase 3 NAFLL ramping.
- **Stock's likely reason**: Guess: stock relies on PMU/PERF state machines rather than open-loop host BAR0 teardown restore with a retained `SavedP0State` baseline.
- **Suspect it when**: `restore_gv100_p0` returns `P0RestoreOutcome::Incomplete` despite Phase 2 writes succeeding and all four NAFLL domains reading back at `saved.orig_ndiv` (for example, `LDIV_0`/`LDIV_1` faulted or drifted after Phase 3, or an asynchronous PMU update moved `VID0_PWM_0`/`VID0_PWM_1` or left live `VID_PWM_TRIGGER` set). In `teardown_gv100_p0` (`pmu_bringup.rs:5614-5633`), a single transient failure retries once after `1 ms` and clears `retained_gv100_p0` with no note if the retry returns `Restored`; a **second** consecutive failure retains `saved_p0`, records `NOTE_P0_RESTORE_INCOMPLETE`, and keeps the recovery slot occupied (`:5596`). On PCI removal (`gpu.rs:2268-2309`), `nv_rs_gpu_retry_gv100_p0_restore` retries the same retained `saved_p0`, returns `-EIO` (`-5`) if still `Incomplete`, and hands off the occupied recovery slot / module pin (`gpu.rs:1791, 2184`).
- **Code**: `src/nvidia/src/gpu/gv100_p0_boost.rs` (`restore_gv100_p0`, comment `stock divergence SD-43`).
- **Status**: Open.

### SD-200: the clocks of a GV100 run open loop

- **Stock:** 580.178.04 sends the PMU requests about these clocks. By the direct calls in the PMU image, two requests
  of unit 0x0d reach the code that reads and writes the four `SW_FREQ_REQ` registers: function 0x0b, which
  `_nv020896rm` (`0x1fdd20`) sends, and function 0x0a with selector 3, whose sender in the RM is not found yet. In one
  recorded stock session on each of two Quadro GV100 and a Tesla V100 PCIe, function 0x0b was sent 20, 20 and 9 times,
  and selector 3 46, 46 and 24 times. Seen in a stock guest on the same three cards (2026-12-25, one reading every 2
  s): bits [3:2] of all four `SW_FREQ_REQ` registers were never 3, so no clock was on the fixed override. While the
  device was open, XBAR, SYS and NVD ran at about 95, 93 and 90 % of the GPC clock (121 of 124 readings within one
  point), the figures of the VBIOS clock program (`_nv012735rm`). The rail moved with the clock: on the Quadros 787.5
  and 812.5 mV at 1447.5 MHz, and 687.5 to 756.25 mV at 1177 to 1342 MHz while the card drew more than 200 W.
- **nvdriver:** sets the fixed override (3) in all four domains. XBAR, SYS and NVD follow the GPC target at 95, 93 and
  90 %, rounded down in whole MHz as in stock (`docs/gv100-fabric-clocks.md`), but not below 555 MHz and not above 1380,
  1410 and 1350 MHz. The percentages are constants, not read from the VBIOS. The voltage for a GPC clock comes from
  constants made for V100-SXM2 boards; the curve of the card can only raise it, and only above 1290 MHz
  (SD-5031). While the PMU has not confirmed the voltage, the
  driver counts the rail 25 mV below its PWM reading, and if that is less than 718.75 mV, all four run at 555 MHz until
  the PMU confirms the voltage. The open-loop thermal targets also honor an explicit fabric limit while it is in
  effect. A retry of a reduction required by that limit cannot raise clocks, even if a GPC sample is lower than the
  last thermal target. A hot descent can complete with followers below their targets.
  With a halted PMU the reading counts as it is. The default rail is 750 mV on a Quadro
  once confirmed, and the boot voltage on the Tesla. A step down for heat that cannot read or move one of the three
  lowers the GPC without it or its own lock. Ramp steps check the request before and after each write. A failed descent
  records the live fixed request when readable for the next tick. Startup and the once-a-second retune confirm the
  resulting GPC request before marking it applied. Until a lower retune is confirmed, thermal recovery uses the
  lower ceiling and leaves the rail as it is. The driver's own write of the PWM lowers the rail
  only when all four are locked and low enough for it. The voltage constants are 750 mV up to 1290 MHz, 837.5 mV at
  1425 MHz and 900 mV from 1530 MHz on, with straight lines between, for the request to the PMU
  and for the driver's own write of the rail's PWM. They lie above stock: on a Tesla V100-SXM2 32 GB stock had 725 mV at
  1297.5 MHz and 750 mV at 1342.5 MHz (figures from an earlier comment in the code), and the constants give 756.25 and
  781.25 mV. The driver's own write works only on a board that does not lock the PWM. It has not been tested on one.
- **Low or unknown rail:** The boot GPC ceiling is 555 MHz on an unsettled or unreadable PWM sample, or at or below 650 mV, until a voltage raise is verified. An active retune at the failed-PMU floor can ramp clocks down after a PWM bus fault without temperature input or writes to VID or LDIV. The ramp stops on a refused clock write. A readable PWM still permits the regular VID sequence.
- **Why:** the driver does not upload the clock groups of `pmu_clk_groups.rs`. With open-loop clocks nothing lowers the
  clock when the rail droops, so the voltage has a margin.
- **Stock's likely reason:** a closed loop can lower a clock when the rail droops, so the rail needs less margin. This
  is read from the design, not measured.
- **Suspect it when:** results are wrong or an SM reports ECC or exception errors on a GV100 under a heavy load with
  steep changes, above all with a raised `v100_p0_gpc_ndiv`, and `v100_p0_gpc_ndiv=0` or a higher `v100_p0_volt_uv`
  makes it go away. Until this change XBAR, SYS and NVD ran at 1380, 1410 and 1350 MHz at every GPC clock. By their
  curves 1410 MHz SYS needs 812.5 to 843.75 mV on these three cards, and owners of other V100 PCIe cards reported wrong
  data with those clocks (#689, #1838, #2124). A card that draws more power than under stock at the same clock points
  here too.
- **Code:** `src/nvidia/src/gpu/gv100_p0_boost.rs` (`fabric_ndiv_for_gpc`, `vid_duty_for_ndiv`) and
  `src/nvidia/src/gpu/pmu_volt.rs` (`target_volt_uv_for_ndiv`); comment `stock divergence SD-200` at `P0_XBAR_NDIV` and
  at the two voltage functions.
- **Status:** open. Measured on the three cards (2026-12-25, one known-answer load after another, compared bit for
  bit): no wrong result at the defaults of then (fixed fabric clocks) or now. Then both Quadros at 800 mV, 220 W. With
  the GPC set to 1440 MHz the results were correct; the power limit held the first card at 1380 MHz or less in every
  sample under load, the second had samples at 1440 MHz. Set to 1485 MHz, both ended in an SM exception within 0.3 s,
  with the clock still at 1485 MHz. Stock's PMU had computed 800 mV for that clock on the first card and 818.75 mV on
  the second (one capture each). So on the first card open loop needs more than the curve; the second was below its
  curve and shows nothing about a margin. Fabric clocks at 95, 93 and 90 % of the GPC clock changed the speed at 750
  mV by at most about 1 %. With a private build that has these fabric clocks and lowers the rail with the clock (712.5
  and 725 mV at 1170 MHz), three matrix products at a 220 W limit took 6 to 9 % less time than at the defaults on the
  first Quadro, and about the same time (within 3 %) on the second.

### SD-5499: the core clock of a Tesla P4 runs open loop at the boot voltage

- **Stock:** 580.196.11 on a Tesla P4 (`10de:1bb3`) raises the core clock through its PMU and Boost 3.0 with the
  voltage of its VF curve: `nvidia-smi` shows 1113 MHz under load, a dependent-integer chain measures about 1075 MHz,
  and it idles at P8, 442 MHz (#897, comment 8219683633). The P-state table of the P4 VBIOS has P8 at GPC2CLK,
  XBAR2CLK and SYS2CLK 911000 kHz and P0 up to 3062000, 2986000 and 2759000 kHz; the boost virtual P-state has
  GPC2CLK 2227000 kHz (`tests/oracles/gp104-p4-clock-tables.txt`, `docs/gp102-p40-clock-controls.md`).
- **nvdriver:** nothing asks the PMU for a clock on GP104, so the VBIOS's P8 multipliers (NDIV 36, 455.6 MHz, or a core at NDIV 35, 443 MHz, as seen on master in
  hw-results p4-baseline) stay
  in the fixed mode of `SW_FREQ_REQ`. With `p4_gpc_ndiv=N` the runtime worker writes the GPC (`0x132a58`), XBAR
  (`0x136458`) and SYS (`0x136e58`) multipliers itself: the GPC to N (at most 88, 1113.75 MHz), XBAR and SYS to 97 and
  90 % of it (the ratio of the P0 maxima above), never below their boot words. Moves are four multipliers, 1 ms apart, followers up
  before the core and down after it, each write read back; when a stepped descent back to the VBIOS's clocks fails, the
  restore writes each request it owns straight to its boot word in one write (for example the GPC from NDIV 80 to 36). It never writes a voltage: the rail PWM words
  (`0x20340`..`0x2034c`) are read at the start and at every 200 ms tick, and a word that changes or does not read
  puts the VBIOS's clocks back. So do 80 °C (until 70 °C), no temperature, `idle_pstate_delay_s` without load when
  `idle_pstate=1` (load is `NV_PGRAPH_STATUS` non-zero or an RM call that schedules work), a request word that is not
  the one it last wrote (left alone, the others go back), a failed write or readback (both stop the controller until
  the runtime restarts), and the runtime stop (unbind, unload, suspend, AER, removal), which restores the exact
  words found. A restore that does not read back is retried at every tick; one that still fails at the stop (five
  tries) is kept with the GPU object, and the next runtime start tries it again before any controller starts. That is
  an attempt, not a guarantee: if it fails again, that runtime starts no controller and does not retry on its ticks
  (the next try is the runtime start after it, with the updated record), and the record lives only as long as the GPU
  object, so device removal or module unload drops it. `dmesg` says `the earlier restore is still not finished` with
  the register and word at each runtime start where the resume or the stop returns an error; a start that cannot take
  the register lock returns without that line, so a missing line does not show that the restore has finished (the
  line `finished the earlier restore` does). A word of
  somebody else is never written. It starts only on a GP104 Tesla P4 whose three requests are in fixed mode, with the core at NDIV 35 or 36
  (that multiplier is then the floor of the clock) and XBAR and SYS not above 36.
- **Why:** on master the P4 runs CUDA at about 457 MHz, 42 % of stock's clock (#897: 8.1 against 53.6 tok/s with
  the memory clock and PCIe gaps). The PMU clock path of #1483 is for a GTX 1080 and is not merged.
- **Stock's likely reason:** its closed loop raises the voltage with the clock and lowers the clock when the rail
  droops; an open loop at a fixed voltage has neither. Read from the design, not measured.
- **Suspect it when:** wrong results, an Xid 13/31/43 or an SM exception on a P4 with `p4_gpc_ndiv` set that goes
  away with `p4_gpc_ndiv=0` or a lower value; a P4 that draws more power than stock at the same clock; or `dmesg`
  shows `p4_gpc_ndiv: stopped` (the register and word it found) or `not started`.
- **Code:** `src/nvidia/src/gpu/gp104_open_loop.rs`, `src/nvidia/kernel/adapter_start.rs` (`P4Clock`), parameter in
  `kernel-open/nvidia/gpu_owner.c`; comment `stock divergence SD-5499` at both Rust sites.
- **Status:** open, opt-in (default `p4_gpc_ndiv=0`). Not run on hardware yet: the highest multiplier that is correct
  at the boot voltage is to be found with a known-answer check at each step (hw-results `p4-core-clock-*`).

### SD-5031: above 1290 MHz the curve of a GV100 can raise the rail

- **Stock:** the PMU takes the rail of every GPC clock from the V/F curve of the card (PERF table `0x20`, VFE
  equations over voltage, temperature and the speed fuse of the die). It moves a fuse value outside the range of the
  VBIOS to the end of that range, and uses the VBIOS default where the fuse has none. It clocks in a closed loop.
- **nvdriver:** for a GPC clock above 1290 MHz the rail is the higher of the constants of SD-200 and the curve of the
  card plus 43.75 mV. The CPU evaluates the curve of the GPC domain, at its worst temperature from 0 to 81 C. It
  counts only if the PMU gave the fuse of this die (not blank), the value is in the range of the VBIOS and
  `v100_p0_volt_uv` is not set; else voltage and clocks are those of every card, and without a set
  `v100_p0_volt_uv` the clock is not above the boost clock of the VBIOS (SD-5479). A clock that the rail or the ceiling
  (the VBIOS maximum, 1,050 mV) does not carry runs lower, by this rule never below 1290 MHz. Up to 1290 MHz the
  curve changes nothing, also where it asks for more than the rail. At the start the rail goes up in two steps,
  because the PMU reads the fuse only after it got the power groups.
- **Why:** the constants were made on V100-SXM2 boards. A slow die needs more: by the VBIOS of a V100 PCIe 937.5 mV
  at 1425 MHz for the slowest die that it allows, where the constants give 837.5 mV. A fuse that the driver does not
  have would make every die the slowest one. The margin is the one of the constants on one V100-SXM2 card at 1425 MHz;
  for other cards and clocks it is inferred, and no test has shown that it is needed or enough.
- **Stock's likely reason:** a closed loop can lower a clock when the rail droops. This is read from the design.
- **Suspect it when:** a clock above 1290 MHz runs lower than asked (`GV100 P0 GPC NDIV request capped`), or a GV100
  takes more power or has a higher rail there than before. The curve does not show that a die is stable.
- **Code:** `src/nvidia/src/gpu/gv100_card_rail.rs` (`floor_uv`, `cap`), `src/nvidia/src/gpu/vfe_eval.rs` (the
  calculation, with the rules of NVIDIA's PMU program), `src/nvidia/kernel/pmu_bringup.rs`
  (`cap_on_rail`, `runtime_startup_card_rail`), `src/nvidia/src/gpu/gv100_p0_boost.rs` (`vid_duty_on_card`); comment
  `stock divergence SD-5031`.
- **Status:** open. Commit `5b281e75a` ran at 1380 MHz on a Tesla V100 PCIe (fuse 1959) and a Quadro GV100 (fuse
  1885), both with the rail that the curve gives, 825 mV. No higher clock ran, no later commit ran, and no card ran the
  check of the settled rail on a board whose PWM the CPU writes.

### SD-5479: a GV100 GPC clock above the VBIOS boost clock is opt-in and needs the curve of the die

- **Stock:** 580.178.04 keeps the GPC clock inside the P0 range of the VBIOS, whose top is the boost entry of
  `VPSTATE` (table `0x38`, parsed by `extract_vbios_vf_profile`): 1380 MHz on a Tesla V100 PCIe 16/32 GB
  (`10de:1db4`/`1db6`), 1530 MHz on a V100-SXM2, the boost clocks of NVIDIA's data sheets for these boards. This is
  read from the tables and the data sheets; no stock function was traced for it in this change.
- **nvdriver:** by default (`v100_p0_gpc_ndiv=511`) the GPC clock stays at or below 1290 MHz, below stock's boost on
  every V100. An explicit `v100_p0_gpc_ndiv` (or its map, or an `nvidia-smi -lgc` floor) above 172 may go above the
  VBIOS boost clock, up to 1530 MHz (204), but only while the rail comes from the V/F curve of this die (SD-5031) or
  from `v100_p0_volt_uv`. Without either, no GPC write is above the VBIOS boost clock (the `VPSTATE` boost entry, else
  its rated entry, else the P0 maximum of the `PSTATE` table), rounded down to a whole NDIV and not below 1290 MHz
  (1290 MHz if the VBIOS gives none): 1380 MHz (184) on a V100 PCIe, unchanged on a V100-SXM2. The limit holds for the
  request and for every clock that a lock floor, a wake or the power governor raises later (`cap_on_rail`). The start
  asks for at most that clock, because the curve is read later in the start; the runtime tick raises the clock once
  the curve is in use. `dmesg` names the request, the limit and the VBIOS boost clock in the `GV100 GPC voltage ...
  V/F curve of this card is not used` line, once for each request. The parameter reads back what
  was asked. The unload restores the clocks and the rail from before the start (`restore_gv100_p0`), as for every
  boost.
- **Why:** without the curve the rail comes from the constants of SD-200, which were made on V100-SXM2 boards that
  boost to 1530 MHz. By the VBIOS of a V100 PCIe its slowest die needs 937.5 mV at 1425 MHz, where the constants give
  837.5 mV. Above the card's own boost clock only the curve of the die shows that the rail is within the card's voltage
  table. A V100 PCIe with an INA3221 gets the curve only with `v100_pmu_power=1`, because the PMU reads the speed fuse
  only after it got the power groups.
- **Stock's likely reason:** the boost clock is the highest clock that NVIDIA qualified for the board's power and
  cooling (250 W, passive, on the PCIe card). This is a guess.
- **Suspect it when:** a V100 PCIe with `v100_p0_gpc_ndiv=190` or `204` runs at 1380 MHz and `dmesg` has the line
  above; or, with the curve in use, a clock above the VBIOS boost gives wrong results, Xid 13/31 or SM ECC errors, or
  more power or heat than the board is made for. `v100_p0_gpc_ndiv=511` is the stock-safe setting.
- **Code:** `src/nvidia/src/gpu/gv100_p0_boost.rs` (`no_curve_gpc_limit`), `src/nvidia/kernel/pmu_bringup.rs`
  (`RuntimeP0State::gpc_limit`, `compute_startup_gpc_and_volt`, `cap_on_rail` and the runtime retune),
  `kernel-open/nvidia/gpu_owner.c` (`nv_rs_pmu_power_log`
  stage 28); comment `stock divergence SD-5479`.
- **Status:** open. Host tests only; the hardware run of the PR measures configs B, D and D2 on a Tesla V100 PCIe 16 GB.

### SD-5199: `core_rail` gives no voltage for cases of the VBIOS that it does not know

- **Stock:** 580.178.04 calculates a core rail voltage for Maxwell in all these cases. A run-time gate turns the mode 2 entries
  of the voltage map on and off (`_nv016415rm`). The minimum of a P-state can be a number and not the name of a map
  entry (`_nv000258rm`; P-state table 4.0, bit 11 clear and bits 9:0 not 0).
- **nvdriver:** `gpu/maxwell_rail.rs` returns an error and no voltage when the state of the mode 2 gate changes the
  result, for a minimum in the number form, for a clock step or a minimum that names no entry of the map, and for
  a range of clock steps that leaves its table, where stock reads other memory. It also returns an error when a board
  correction has no map entry to correct. Stock fails too for GM107 (`_nv060909rm`), but does not check for GM200
  (`_nv060910rm`).
  `gpu/maxwell_cstep_boost.rs` reads BOOST table 1.1 only. Stock also takes 1.0 (`_nv000243rm`).
  `gpu/vbios_vdt50.rs` refuses regulator mode 1, whose levels stock takes from voltage map entries (`_nv000251rm`),
  a PWM period that is 0 or has more than 12 bits, a PWM scale of 0, and PWM limits outside 400 to 1600 mV. It does
  not use a level of 0 V in a mode 0 entry.
- **Why:** the VBIOS does not have the state of the mode 2 gate, and the number form is not derived. A voltage that is
  too low can hang the card, so there is no guess. In 1,160 board images, BOOST 1.0 is only in 27 Fermi images and one
  Pascal image, and regulator mode 1 is only in two Kepler images.
- **Stock's likely reason:** the gate is part of its run-time state (`volt+0x6ca`, `+0x6cb` and `+0x153`). What sets
  it is not traced.
- **Suspect it when:** a Kepler or Maxwell board, for example a GTX Titan Black, keeps its boot clocks in some
  P-states although its VBIOS has clock steps for them. Nothing calls `core_rail` yet.
- **Code:** `src/nvidia/src/gpu/maxwell_rail.rs` (`core_rail`), `src/nvidia/src/gpu/vbios_vdt50.rs` (`vdt50_round_up`),
  `src/nvidia/src/gpu/maxwell_cstep_boost.rs` (`boost11`).
- **Status:** open.

### SD-4518: Pascal `0x208090a2` recalibrates ADC fuses live from BAR0 instead of cached init-time calibration
- **Stock:** 580.178.04 `_nv021167rm` reads GP10x ADC fuses once at `OBJCLK` init and caches slope/intercept; `0x208090a2` (`_nv057510rm` -> `_nv012403rm`) returns cached values without BAR0 reads.
- **nvdriver:** `clk_adc_devices_control_tesla` re-reads BAR0 fuses via `tesla_adc_calibrate` for `req_mask` on nonzero queries and normalizes any BAR0 PRI fault or provider error to `NV_ERR_NOT_SUPPORTED` (params untouched).
- **Why:** `VbiosTeslaClocks` caches VBIOS ADC descriptors and fallback calibration, not BAR0-fused calibration words.
- **Stock's likely reason:** GP10x ADC calibration fuses (`0x2164c`..`0x2166c`) are static OTP silicon values, so caching them once in `OBJCLK` init (`_nv021167rm`) avoids repeated BAR0 PRI reads on later `0x208090a2` calls (inferred from the init-time fuse decode vs in-memory control readout).
- **Suspect it when:** a post-init BAR0 PRI/provider failure makes `0x208090a2` return `NV_ERR_NOT_SUPPORTED` where stock serves cached init-time calibration.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`clk_adc_devices_control_tesla`, `stock divergence SD-4518`). **Status:** open.

### SD-5070: GP104 MCLK substate busy-trigger guard and reverse-order rollback

- **Stock:** 580.178.04 `nv-kernel.o_binary` `_nv017819rm` (`0x10a330`, GP104 OBJBIF slot `0x630`; same sequence in GV100 `_nv017819rm`, `reports/gpu-gv100-load-children.txt:36-42`, and GP106 `_nv017821rm`, `tools/gp106/mclk.py:456-471`) writes `0x88a10`, reads `0x88a20`, and unconditionally writes `old | 1` without checking whether `0x88a20[0]` is already busy. On timeout or mid-sequence error, stock keeps earlier partial register writes in place (`reports/gpu-gv100-load-children.txt:56-65`).
- **nvdriver:** `substate_step` reads `0x88a20` before touching `0x88a10` and returns `INVALID_STATE` if `0x88a20[0]` (`SUBSTATE_TRIGGER_BIT`) is already set; `RollbackLog::rollback` restores earlier journaled writes in reverse first-touch order on any read/write failure, PRI fault, or substate poll timeout, recording any failed restoration writes in `Gp104LatchError`. Whether writing the saved pre-trigger `0x88a20` word cancels an in-flight hardware handshake and whether restoring `0x88a10` / latch registers after a substate timeout cleanly restores hardware timing state are **unverified** on GP104 hardware.
- **Why:** Prevents overwriting `0x88a10` during an active `0x88a20[0]` handshake or journaling an asserted trigger bit that rollback would re-assert, and attempts best-effort cleanup of prior latch/rank writes instead of leaving a partially latched register state on failure.
- **Stock's likely reason:** Guess: stock relies on outer RM clock/perf sequencer serialization so `0x88a20[0]` is idle on entry, and handles failed clock transitions at a higher level rather than rolling back individual BAR0 writes.
- **Suspect it when:** `0x88a20[0]` is already asserted and `program_substate_timing` fails closed with `INVALID_STATE` and zero writes—or `execute_latch_and_rank_sequence` fails closed with `INVALID_STATE` leaving the substate registers (`0x88a10`/`0x88a20`) and FBPA `0x50` untouched after its prior latch-register writes (`0x88150`/`0x8b980`/`0x8b900`) and attempted `with_rollback` restoration—or any failed GP104 MCLK sequence issues reverse restoration writes to `0x88150`/`0x8b980`/`0x8b900`/`0x88a10`/`0x88a20`/FBPA `0x50`.
- **Code:** `src/nvidia/src/gpu/gp104_mclk_latch.rs` (`RollbackLog::rollback`, `substate_step`, `program_substate_timing`, comment `stock divergence SD-5070`).
- **Status:** open (handshake-cancel and post-timeout timing-restore behavior on GP104 hardware are unverified).

### SD-5489: Tesla P4 GDDR5 stays at its start clock; `gp104_mclk_p0=1` only checks the P0 preconditions

- **Stock:** 580.196.11 on a Tesla P4 (`10de:1bb3`, VBIOS `86.04.55.00.01`) runs the GDDR5 at 405 MHz in idle P8
  (reference route, `0x1373f4 = 0x1111`, `0x132024 = 0x00043b01`) and at 2999.7 MHz (3003 MHz nominal) in P0 under
  CUDA load (cascaded route, `0x1373f4 = 0x12`, `0x132024 = 0x00053201`, `0x132004 = 0x00010b01`). `[O]` read-only BAR0
  captures in `src/nvidia/src/gpu/gm107_clock.rs` (`TESLA_P4_STOCK_P8`/`_P0`); nvidia-smi shows 405 and 2999 MHz
  (nvdriver #897, comment 8219683633). On the other GDDR5 Pascal boards that were traced (P106-090 #2191, Tesla P40
  #3840, GTX 1070 Ti #1483) stock makes the switch with PMU sequencer (`RM_PMU_UNIT_SEQ`) scripts that stop the frame
  buffer (`FB_STOP`), reprogram REFMPLL/DRAMPLL, retrain the GDDR5 and restart it.
- **nvdriver:** never changes the P4 memory clock. The card runs at whatever clock it was started at (1251 MHz in
  #897: D2D copies 9.4 vs 71.5 GB/s stock, together with the core clock). `gp104_mclk_p0=1` reads the memory clock
  route, the PLL words, the FBPA training status and `0x50` rank of all four FBPs and the substate control `0x88a20`,
  decodes the VBIOS Memory Clock Table, and logs a verdict (`bringup note 4c470460`) and the raw words
  (`4c470470`..`4c470485`) at start, then compares them again at teardown (`4c470461`). It writes no register.
- **Why:** the switch is a board-specific sequencer script. No stock trace of a Tesla P4 switch exists, and the words
  that differ between the traced boards (FBVDDQ GPIO `0xd638`/`0xd604`, FBPA `0x200`, pad calibration, training
  control words) are not in the VBIOS tables nvdriver decodes. A wrong FBVDDQ GPIO or training word can hang the
  card or corrupt VRAM, so none is guessed from another board. The host cannot run the switch itself: while
  `FB_STOP` is asserted the frame buffer gets no requests, and the script's nanosecond waits and polls
  (`0x900974` training, `0x137390` PLL lock) run on the PMU; a host sequence in a VFIO guest has neither the timing
  nor a way to stop the frame buffer without the PMU.
- **Stock's likely reason:** the P8 <-> P0 switch is part of its perf state machine (P-state change on load), which
  runs the VBIOS-selected sequencer script for the board's memory type and strap.
- **Suspect it when:** a Tesla P4 shows a memory clock other than 405/2999 MHz in nvidia-smi or the live decode, or
  memory-bound work (D2D copies, LLM token generation) runs well below stock while the core clock and PCIe link
  match. With `gp104_mclk_p0=1`, note `4c470460` bits `[31:28]` name the first failed precondition (`9` = every
  precondition held and only the script is missing) and `[15:0]` the MHz.
- **Code:** `src/nvidia/src/gpu/gp104_mclk_check.rs` (`preflight`, `Refusal::NoTracedScript`, comment
  `stock divergence SD-5489`), `src/nvidia/kernel/adapter_start.rs` (`gp104_mclk_check_start`, `gp104_mclk_check_end`).
- **Status:** open. Closes when a traced Tesla P4 P8 <-> P0 sequencer script is wired behind the same parameter.

### SD-5211: the OBJBIF BLCG table load consults a new object's policy state, not the registry words

- **Stock:** the OBJBIF BLCG table load (`_nv030976rm` regions `0x0` and `0x8b000`, registers `0x884e8` and `0x8e000`) runs `_nv030976rm` -> `_nv031034rm` -> `_nv031133`/`_nv031134rm` (`reports/gpu-gv100-register-policy.txt`). `_nv031034rm(gpu, feature, descriptor)` (`ffffffffc20e2e00`, `reports/original-live-init-pt-3/kallsyms.txt:213300`) reads the registry-derived words of the GPU object: `_nv030843rm` (`ffffffffc20e4180`, bound by `_nv005978rm`, called by the post-construct routine `_nv031028rm` before the engines are created) fills GPU+6a6c (`RMPowerFeature`, `0` when absent), GPU+6a70 (`RMPowerFeature2`, `0`), GPU+6a98 (`RMClkSlowDown`, `0`), GPU+6a78 (`RMElcg`, `0`), GPU+6a80 (`RMBlcg`, `ffffffff` when present), GPU+6a84 (`RMFspg`, `0`), GPU+6a88 (`RMSlcg`, `ffffffff`), byte GPU+6d62 (`RMDisableFeatureDisablement`, stored only when present) and GPU+6d41 (`RmWar1760398 == 1`); no other store to GPU+6d62 or GPU+6d41 exists in the object (`reports/gpu-clock-gating-providers-validation.json`, item `1_feature_state_and_record`). Field 0 returns the GPU+6e8 result — bound by `_nv005982rm` to `_nv031029rm` (`ffffffffc26d66b0`), which returns `0` on GV100 — unless byte GPU+6d62 is set; field 2 looks the (feature, descriptor) pair up in the 41-row table at `.data+0x40c00`.
- **nvdriver:** the opt-in provider (`gv100_cg=2`, #1803) runs the translation with the state a new GPU object holds before any registry read: `policy_state()` keeps GPU+6a6c and GPU+6a80 zero, GPU+6d62 clear and the GPU+22c8 -> owner +11d8 -> child +183 gate clear, so `_nv031034rm` returns the default state `0` for both regions and both tables load as enabled — the values the traced first open shows. Reading the live registry words through `read_registry_overrides` (the `gr_bringup` path) is a follow-up.
- **Why:** the provider is an opt-in diagnostic reproduction of the traced first open; the traced machine set none of those `NVreg_` values (checked 2026-11-19), so zero inputs reproduce the traced writes exactly. Live registry reads are not wired into this path yet.
- **Stock's likely reason:** guess: the registry words let an administrator disable or reshape the BLCG/SLCG table writes per machine; the feature state decides which table entries are written and which are zeroed.
- **Suspect it when:** a machine where stock's `_nv030843rm` found `RMBlcg`, `RMPowerFeature` or `RMDisableFeatureDisablement` set (the `NVreg_` values present) shows nvdriver's OBJBIF load writing both tables enabled where stock writes a different set, or a `_nv031034rm` field that should come from the registry words comes from the GPU+6e8 default instead.
- **Code:** `src/nvidia/kernel/gv100_objbus_load.rs` (`policy_state`, header comment `stock divergence SD-5211`).
- **Status:** open.

### SD-5211b: the OBJBIF BLCG table load does not persist its GPU+6d90 policy record

- **Stock:** the policy path commits the state it consulted: `_nv031134rm` (24-byte rows in the table at `.data+0x41120`, `reports/gpu-gv100-error-policy-table.json`, `source_sha256 5269a23f…`) writes thirteen words at GPU+6d90 and engine field bytes at GPU+6dc4 onward; only the diagnostic dump `_nv013522rm` reads them back (`reports/gpu-clock-gating-providers-validation.json`, item `1_feature_state_and_record`, `state_written`).
- **nvdriver:** `load_objbif` passes a local `gpu_6d90` mirror into `register_policy::apply`; the mirror is updated and dropped when the provider returns. Nothing is persisted into the object and no dump reads it.
- **Why:** the provider is a diagnostic BAR0 write sequence whose two physical writes are the whole oracle; persisting the object record would need the object-memory surface this BAR0-only provider does not have.
- **Stock's likely reason:** guess: the record is a debug trace of which feature state the table load used, kept for the diagnostic dump.
- **Suspect it when:** a `_nv013522rm`-equivalent diagnostic dump taken after nvdriver's OBJBIF load shows a stale or zero GPU+6d90 record and GPU+6dc4 bytes where stock shows the policy words of the load that ran.
- **Code:** `src/nvidia/kernel/gv100_objbus_load.rs` (`load_objbif`, comment `stock divergence SD-5211b`).
- **Status:** open.

### SD-5492: a GV100's HBM2 clock can be raised above the factory clock (`v100_hbm_ndiv`)

- **Stock:** 580.178.04 leaves the HBM2 PLL of a GV100 at the clock the VBIOS set, 877.5 MHz (NDIV 65, 27 MHz / 2)
  on a Tesla V100 PCIe 16 GB (`0x1db4`) and SXM2 board (the 877 MHz, 900 GB/s of NVIDIA's datasheet), and we know
  of no step of it at run time (SD-192).
- **nvdriver:** with `v100_hbm_ndiv` (or `v100_hbm_ndiv_map`) above the factory NDIV (at most 82) it writes `HBMPLL_COEFF_MC` (`0x98bc98`)
  once at module load, after the precharge step (SD-193), and waits for every enabled FBPA PLL to lock and read back
  the new coefficient; otherwise it rolls back. Default `0` writes nothing. The rungs are 13.5 MHz apart; 82
  (1107 MHz, a V100S's factory clock) is the ceiling, and no board gets more.
  - ECC: a raise is made only when DRAM ECC is on (`0x9a050c` bit 0, the register `ecc.mode.current` is read from).
    With ECC off, or an unreadable register, the start logs "DRAM ECC is off" and refuses every target above the
    factory clock until a bring-up with ECC on; lowering still works. The FBPA SEC/DED counters are sampled before the
    raise and every second after it: a new single-bit error steps one rung down the ladder 82, 78, 74, 70, 67, 65, and a
    double-bit error or an ECC Xid goes straight to the factory clock and keeps it there for the rest of the load
    unless a new explicit sysfs write asks again.
  - Unload: the teardown writes back the factory coefficient and reads it back. If that fails, the coefficient is kept
    on the GPU object, and the next start on the same object restores it before anything else. A clock found above
    877.5 MHz at a start (a raise that an earlier load could not undo before its module went) is not taken as the
    factory clock: the teardown and `v100_hbm_ndiv=0` go to 877.5 MHz, and the start takes a backoff slot for that
    restore even when nothing was requested, so this is the one case where the default writes the PLL (once, at
    unload). This holds only on the boards whose factory clock is known (`known_factory_ndiv`: SXM2 and PCIe
    16/32 GB at 877.5 MHz, V100S PCIe at 1107 MHz); any other board (SXM3 `0x1db8`, FHHL, Quadro) keeps the clock
    it was found at.
  - A sysfs write after load is applied on the first 1 s tick with no GPU work: zero GR and FB busy counters and no
    channel control or new RM object since the last tick. Only a step down after an ECC error quiesces the engines
    itself (SD-192). A raise never does: the runlist pause does not hold off BAR1 accesses, and in the SD-192 run 48
    words read through a busy BAR1 mapping around a step were wrong. NVML queries of a client that is already open
    do not count as work (they are plain controls), but each new `nvidia-smi` process allocates RM objects, so
    sampling with `nvidia-smi` every second, or an LLM server under steady load, can hold a live write off for as long
    as it lasts. The supported way is to set the value at module load.
- **Why:** HBM2 bandwidth limits LLM token generation and memory-bound kernels; the matrix measured +26.6% STREAM at
  NDIV 82 on SXM2 boards. ECC is what makes the raise checkable, so it is a precondition. A live raise is a
  convenience and is not worth an active quiesce that is known to miss BAR1 traffic.
- **Stock's likely reason:** guess: NVIDIA validates each board at one memory clock, and ECC and HBM2 timing margins
  are qualified there.
- **Suspect it when:** a card loaded with `v100_hbm_ndiv` shows new ECC counts, Xid 48/63/64/94/95, wrong results or
  a memory clock above 877 MHz after `rmmod`; a sysfs write that never takes effect (the card was never idle for a
  second); or "DRAM ECC is off" on a card that should have ECC.
- **Code:** `src/nvidia/src/gpu/hbm_clock.rs` (`dram_ecc_guards_raise`, `HbmSession::refuse_raises_without_ecc`,
  `HbmSession::set_backoff_device_id`, `HBM_BACKOFF_LADDER`), `src/nvidia/kernel/pmu_bringup.rs`
  (`runtime_hbm_startup`, `runtime_hbm_teardown`), `kernel-open/nvidia/gpu_owner.c` (`v100_hbm_ndiv`).
- **Status:** open.

---

### SD-5491: `nvdriver-tune` calibrates each GV100's HBM2 and P0 GPC clock and lowers it after faults

- **Stock:** 580.178.04 ships no per-card calibrator: the `.run` package's userspace tools (`nvidia-smi`,
  `nvidia-persistenced`, `nvidia-settings`, `nvidia-modprobe`) change clocks only on an explicit request
  (`nvidia-smi -ac`/`-lgc`/`-lmc`), and `nvidia.ko` has no parameter for a per-card HBM2 or GPC clock. The GPU runs
  its VBIOS clocks: HBM2 at 877 MHz on a V100 (`nvidia-smi -q -d CLOCK`, `Max Clocks: Memory 877 MHz`) and the GPC
  clock boosting up to the VBIOS VPSTATE boost entry: 1530 MHz on SXM2, measured under stock 580.178.04 at 100 %
  load in docs/FIELD_REPORTS.md ("Clock behaviour"); 1380 MHz on a V100 PCIe board per NVIDIA's Tesla V100 PCIe
  product specification (GPU Boost Clock 1380 MHz, 250 W). The stock 580.178.04 `clocks.max.sm` of a 10de:1db4 is
  recorded by the `v100-pcie-baseline-unlocks` hardware run (config A, step 6).
- **nvdriver:** `nvdriver-tune` (installed by `install.sh`, opt-out with `AUTO_TUNE=0`) probes idle GV100s on the HBM2
  ladder `82 → 65` and the GPC ladder `190 → 172`, capped at the card's rated boost (NVML max SM clock, else the PCI
  device ID), writes the highest passing rungs to `v100_hbm_ndiv_map` / `v100_p0_gpc_ndiv_map`, and lowers a card one
  rung on a later attributed Xid/ECC/HBM2 backoff. `nvdriver-tune reset` removes the entries; an unload of
  `nvidia_rs` drops the module parameters, so the next load starts at the driver defaults until `apply` runs.
- **Why:** HBM2 and GPC headroom differs per card; a saved, fault-ratcheted ceiling per card gives the speedup
  without a fixed overclock for every card (docs/AUTO_TUNE.md).
- **Stock's likely reason:** guess: stock guarantees only the rated clocks and validates every card at them.
- **Suspect it when:** a card has ECC errors, Xids or wrong results only with `nvdriver-tune.service` running, or
  clocks differ between two identical cards; compare with `nvdriver-tune reset --gpu <BDF>` or `AUTO_TUNE=0`.
- **Code:** `src/tools/nvdriver-tune/src/calibrate.rs` (`calibrate_gpus_skipping`, `stock divergence SD-5491`).
- **Status:** open. The installer enables it by default; making it opt-in is an `install.sh` change.

## Memory and BAR1

### SD-5204 — Device physicality on EGM requests and duplicated Devices

- **Stock:** [S] 580.178.04 `rmapi_deprecated_vidheapctrl.c:137–148` selects class 0x42 for nonvirtual
  USE_EGM requests. `egm_mem.c:62–75,268–269` checks the platform and uses the requested physicality.
  The Device override belongs to class 0x40 (`video_mem.c:594–602`, no USE_EGM exception there).
  Device inherits a false `resCanCopy` (`g_device_nvoc.c:1139–1142`, `rs_resource.c:335–340`).
- **nvdriver:** [A] The heap adapter can serve USE_EGM through ordinary video memory. A USE_EGM block
  keeps its input physicality on both the host and legacy 0x40 routes. A host Device duplicate gets
  the source default at copy time. Later changes affect only the handle used for SET.
- **Why:** [A] A forced 128 KiB alignment fits an aligned run but exceeds a 64 KiB scatter frame.
  Applying a NONCONTIGUOUS default there can turn a working allocation into INVALID_ARGUMENT.
  Keeping the existing Device copy preserves callers that use the duplicate.
- **Stock's likely reason:** Guess: separate classes let RM check extended memory support independently.
- **Suspect it when:** A USE_EGM heap request succeeds on ordinary VRAM or two Device handles give
  different placement after SET on just one of them.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`prepare_video_request`) and `node.rs` (`dup_object`).
- **Status:** open. The host tests cover placement in a simulated heap. No hardware EGM result.

### SD-5029 — Saved static BAR1 length in PCI sysfs

- **Stock:** The 580.178.04 Linux PCI driver does not publish a per-binding sysfs field for the verified
  static BAR1 mapping length (580.178.04 `kernel-open/nvidia/nv-pci.c`, `nv_pci_driver`).
- **nvdriver:** `nvdriver/bar1_static_bytes` reports the verified static prefix of the current GV100 runtime.
  The read uses saved state and returns `ENODATA` when the current runtime has no verified publication.
- **Why:** Allow a management tool to query the current static extent without opening or waking the GPU.
- **Stock's likely reason:** Guess: static window details are internal to RM's BAR1 manager.
- **Suspect it when:** A tool sees the extra file under the PCI binding, or sees `ENODATA` on a cold or GSP binding.
- **Code:** `kernel-open/nvidia/pci_driver.c` (`bar1_static_bytes`, comment `stock divergence SD-5029`).
- **Status:** open.

### SD-26: Prepend a 4 KiB guard page to large AMD-Vi translating scatterlists to avoid `NextLevel=7` IOTLB cliffs

- **Stock**: `nv_dma_map_scatterlist()` (`kernel-open/nvidia/nv-dma.c:326-369` in `580.178.04`, `:356-399` in `620.73.04`) builds a scatterlist over `pages[0..count)` directly without a leading guard page and maps it with one `dma_map_sg()` call.
- **nvdriver**: On a device translated by an AMD-Vi v1 page table (`nv_rs_dev_has_amdv1_8k_iommu`: a non-identity `iommu_domain` with 8 KiB in `pgsize_bitmap`, on an IOMMU instance the AMD-Vi driver registered as `ivhd<n>`; another IOMMU advertising 8 KiB pages, such as virtio-iommu, does not qualify, and neither does an untrusted PCI device, whose scatterlist entries the kernel maps one by one), `nv_rs_rmapi_dma_try_pad_amdv1_sgt()` prepends a private zeroed 4 KiB guard page (`SG[0]`, non-adjacent PFN to `pages[0]`) for allocations from 32 MiB up to the DMA segment boundary (4 GiB with the guard page; `iommu_dma_map_sg()` re-aligns the segment that would cross it, which undoes the shift behind it) when unpadded `NextLevel=7` coverage reaches `min(total_bytes / 8, 32 MiB)`, the buffer is not predominantly `>= 512 KiB` / 2 MiB THP-covered (`fast_large <= total_bytes / 2`), and shifting by `+4 KiB` strictly reduces `8 KiB .. 256 KiB` `NextLevel=7` IOMMU PTE coverage. The DMA base (`nv_rs_rmapi_dma_single_sg_base`), the page addresses (`nv_rs_rmapi_dma_load_segments`) and the walk behind the range syncs and the needs-sync check (`struct nv_rs_dma_sg_walk`) offset past `nv_rs_rmapi_dma_sg_lead_bytes(dm)`. `nv_rs_rmapi_dma_load_segments()` judges the DMA segments by the rule of SD-79 with and without a guard page, and does not count the guard page as one of the allocation's pages. A padded table that does not map or is refused is retried once without the guard page. The single-segment lookup (`nv_rs_rmapi_os_dma_single_seg`) returns the address behind the guard page; UVM takes the PTE size from that address, so a buffer whose segment starts on 2 MiB gets 4 KiB PTEs unless its GPU address is offset by the same 4 KiB. A guard page that comes back as a DMA segment of its own makes that lookup decline, and UVM uses the batched one. The guard page is charged to the memory budget with the part of its scatterlist that the map did not already pay for; its temporary peak (two candidate pages and both tables) is admitted first, and when that fails the buffer keeps the unpadded table. Without a guard page (every other IOMMU or domain, and smaller or THP-backed buffers) the scatterlist and the per-page fallback are unchanged. So are the charges and status codes, with one exception that applies on every platform: `sg_pad_page` and `sg_pad_charge` grow the header of `struct nv_rs_rmapi_dma_map` by 16 bytes (216 to 232 on 64-bit), the size of two page addresses, and `nv_rs_rmapi_dma_array_pages()` charges the header with the addresses behind it. A map of `512 * k + 484` or `512 * k + 485` pages (`k >= 0`, 4 KiB pages) therefore costs one budget page more than without the two fields, and with exactly the old price left it is refused with `NO_MEMORY`; every other page count costs the same. The extra page is charged because the larger record does spill into it.
- **Why**: Linux's AMD-Vi `iommu_map_nosync()` emits `NextLevel=7` (`8 KiB .. 256 KiB`) PTEs whenever a contiguous physical run matches IOVA bit 12 without reaching 512 KiB alignment; buffers exceeding Zen 3 / AMD-Vi IOTLB capacity (~32–64 MiB) suffer a -18% to -29% DMA / SM zero-copy throughput cliff. Flipping bit 12 of `(iova ^ phys)` via a 4 KiB leading guard page turns those runs into native 4 KiB IOMMU PTEs without changing any backing physical page. Runs that had the other parity can become `NextLevel=7` in turn, so padding lowers the estimated coverage but does not always remove it. The cliff was measured on one Zen 3 host; other AMD-Vi generations take the same path unmeasured.
- **Stock's likely reason** *(guess)*: Stock leaves scatterlist construction uniform across all IOMMU drivers and relies on host IOMMU policy / passthrough mode (`iommu=pt`) rather than working around AMD-Vi `NextLevel=7` IOTLB thrashing in the driver.
- **Suspect it when**: DMA addresses, single-segment IOVA bases, or non-coherent DMA sync ranges on AMD-Vi translating domains appear shifted by 4 KiB (`PAGE_SIZE`); when a large buffer mapped there holds more pages of the `memory_max` budget than an unpadded one, so that its sync index or a later allocation or map near the limit is refused; when, on any platform, an allocation or lookup of `512 * k + 484` or `512 * k + 485` pages is refused near the `memory_max` limit although what it cost without the two guard-page fields would still fit; or when the GPU maps a large system-memory buffer on an AMD host with 4 KiB PTEs although its pages are 64 KiB or 2 MiB contiguous: the shift takes the alignment those PTE sizes need.
- **Code**: `kernel-open/nvidia/rmapi_node.c` (`nv_rs_dev_has_amdv1_8k_iommu`, `nv_rs_rmapi_dma_try_pad_amdv1_sgt`, `nv_rs_rmapi_dma_sg_lead_bytes`, `struct nv_rs_dma_sg_walk`, `nv_rs_rmapi_dma_load_segments`).
- **Status**: Open.

### SD-130: a Maxwell or Pascal card that nothing initialized is refused, not initialized
- **Stock:** the first open runs the VBIOS start program (devinit) when the system firmware did not, and then reads the
  memory size. When the start fails, the open fails with `-EIO` (`rm_init_adapter failed` in `nv.c`).
- **nvdriver:** runs devinit by default only on the GTX 1080 Ti, Tesla P40, GTX 1070, Tesla P4 and Quadro P400, and with
  `pascal_cold_post_unverified=1` on other GP102, GP104 (not GTX 1080), GP106, GP107 and GP108 cards. With
  `gp100_cold_post=1` it runs devinit on a Tesla P100 PCIe 16 GB (`10de:15f8`) too, only from the exact power-on
  state and once per card and module load. After the kernel called the driver's `.resume` or `.restore`, a P100
  whose last start succeeded and that reads cold may start once more, also when it lost its power before the sleep.
  This ends when the card reads as started at that resume or before a later runtime suspend. When a start is refused,
  the open fails with `-ENODEV`. On any other card without a measured size the open fails with `-EIO`, a log line and
  note `4c470020`. It does not choose a size. A P100's size counts only while `0x2240c` bit 1 says that devinit ran.
  The start after system sleep, or after D3cold with `rtd3_enable=1`, follows the same rule.
- **Why:** devinit is not proven on the other cards, and a chosen size (16 GiB before) offers memory that does not exist.
- **Stock's likely reason:** guess: a second card is often not initialized by the system firmware, and must work too.
- **Suspect it when:** the kernel log says "its memory size cannot be measured", and `nvidia-smi` does not list the card.
- **Code:** `legacy_runtime_capacity` in `src/nvidia/src/mmu/vram.rs`, `boot_maxwell_pascal_pre_gsp_inner` in
  `src/nvidia/kernel/adapter_start.rs`, `src/nvidia/src/gpu/gp100_cold_post.rs`.
- **Status:** open.

### SD-31 — GV100 automatic internal VRAM reserve rounds to 2 MiB (`212 MiB + FB / 512`) instead of stock's exact per-heap split

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`_nv043851rm`, `_nv043815rm`, `_nv043944rm`, `_nv043943rm`) [D] and Tesla V100-SXM2-32GB CUDA parity captures (`total_mem = 34,072,559,616` B, reserving `273.875 MiB` below 32 GiB) [O]. Stock computes the usable heap by subtracting dynamic instance/BAR/display reserves plus RM-internal fixed terms (`1 MiB`, `2 MiB`, `0x70000`, `120 MiB`) and a 4 KiB page-table array sized at `FB / 512` (`64 MiB` on 32 GiB, `32 MiB` on 16 GiB), plus optional `RMIncreaseRsvdMemorySizeMB`.
- **nvdriver**: When `v100_internal_vram_mb=0` (default), `default_gv100_internal_reserve_mb` reserves `212 MiB + FB / 512` rounded up to an even MiB and clamped to `192..=1024 MiB` (`276 MiB` on 32 GiB -> `total_mem = 34,070,331,392` B, `2.125 MiB` more reserved than stock; `244 MiB` on 16 GiB). Explicit non-zero `v100_internal_vram_mb` overrides the automatic reserve within `192..=1024 MiB` (even-MiB rounded).
- **Why**: Keeps the GV100 user heap ceiling 2 MiB-aligned for BAR1 2 MiB huge-page identity mapping while matching stock's `FB / 512` scaling within `~2 MiB` (eliminating `236 MiB` of the prior `512 MiB` fixed-reserve gap on 32 GiB V100s) without reproducing every sub-MiB dynamic RM-internal carve-out.
- **Stock's likely reason**: Guess: stock tracks each RM-internal allocation (BAR/instance/display/page-table heap splits) individually and exposes exact 64 KiB-granular heap bounds rather than reserving one 2 MiB-aligned top window.
- **Suspect it when**: `CU_DEVICE_ATTRIBUTE_TOTAL_MEMORY` or `nvidia-smi` `memory.reserved` on a GV100 differs from stock 580.178.04 by `~2.125 MiB` on 32 GiB (`34,070,331,392` vs `34,072,559,616` B) or `~2 MiB` on 16 GiB, or when a heavy context-count workload exhausts the top internal allocator window (recoverable via `v100_internal_vram_mb=512`).
- **Code**: `src/nvidia/src/mmu/vram.rs` (`GV100_INTERNAL_RESERVE_MB_BASE`, `GV100_INTERNAL_RESERVE_MB_DEFAULT`, `default_gv100_internal_reserve_mb`, `gv100_vram_window_with_reserve`, comment `stock divergence SD-31`).
- **Status**: Open.

### SD-50: a CE scrub push is cut into other pieces than stock's
- **Stock:** 580.178.04 `ceutilsMemset_IMPL` (`kernel/gpu/mem_mgr/ce_utils.c:557-681`, `_nv019134rm` in
  `nv-kernel.o_binary`) launches up to `0xffffffff` bytes at a time with 1-byte remap elements. Each launch has
  its own GPFIFO entry, which ends in a host semaphore release (`channelAddHostSema`, `RELEASE_WFI_DIS`) that
  only frees the entry. The finish payload is released once, by the last launch of the memset. On Hopper and
  later, a fast-scrubber channel uses `MEMORY_SCRUB_ENABLE` launches instead (`channelFillPbFastScrub`).
- **nvdriver:** one GPFIFO entry holds a push of up to 1 GiB: launches of up to 512 MiB with 16-byte elements or
  256 MiB with 8-byte or 1-byte ones, and a 1-byte tail. Every push releases its own payload on its last launch.
  There is no host semaphore; a push slot is reused once its payload has been seen. The fast scrubber is not used.
- **Not a divergence:** the completion rule. Launches before the last are `PIPELINED` without flush or semaphore
  (`LAUNCH_DMA` `0x04002581`), the last one adds the SYS flush and the one-word release (`0x0400258d`), and a
  payload counts as completion of everything before it. The words are the same bits as stock's
  (`tools/generate_ce_scrub_oracle.py`). Stock's UVM also puts several pipelined memsets in one push behind one
  final SYS-flushed release (`uvm_va_block.c:2865-2888`).
- **Why:** the cut is the one nvdriver's CE scrubber already used; the change to pipelined launches kept it. Capping
  a launch at 256 or 512 MiB and a push at 1 GiB keeps each submission short.
- **Stock's likely reason:** guess: byte elements need no alignment or tail handling, and one launch per entry lets
  one push-buffer block size fit every CeUtils operation.
- **Suspect it when:** VRAM handed out after a scrub is not zero, above all at a 256 or 512 MiB boundary, in the
  last 1 to 15 bytes, or in a range that does not start on 16 bytes; or a scrub times out on Hopper or later.
- **Code:** `src/nvidia/src/gpu/gv100_ce_scrub.rs` (`encode_phys_memset_zero_push_pipelined`, comment
  `stock divergence SD-50`), `src/nvidia/kernel/ga10x_scrub.rs` (`encode_scrub_push`).
- **Status:** open. A readback right after the payload was observed found no uncleared word on TU106 (GSP-RM 580.178.04)
  and AD102 (GSP-RM 620.85.02), 2026-12-22, PR #2165. It sampled `submit_range` pushes; other chips were not tested.

### SD-255: a wait for the copy engine's scrubs ends after 2 s

- **Stock:** `_scrubWaitAndSave`, `_waitForPayload` and `scrubberDestruct` (580.178.04 `mem_scrub.c`) wait
  `GPU_TIMEOUT_DEFAULT`: 4 s, 30 s in compute mode, 1.8 s on a vGPU host (`osGetTimeoutParams`, `os.c:2005`). An
  allocation or a free whose wait times out leaves the scrubber up.
- **nvdriver:** every wait on the scrub channel of a GPU with GSP-RM ends after 2 s (`SCRUB_TIMEOUT_US`). An allocation
  that waits for a frame, or a free that waits for room in the ring, fails its wait and leaves the channel up, as stock.
  A zero or a copy that is itself waited for stops the channel. The CPU then zeroes what was pending, and the channel is
  made anew.
- **Why:** the waits hold the RM API node's lock, all but the one of SD-278. The queue is at most one zero of the video
  memory, 0.4 s on an RTX 4090.
- **Stock's likely reason:** Guess: one limit for all waits on a GPU, without a scrubber in mind.
- **Suspect it when:** klog has "CE scrubber timeout/error, retiring" or "CE copy timeout/error, retiring", and
  allocations are slow or fail for a while after that, on a GPU or a link that needs more than 2 s for the queue.
- **Code:** `src/nvidia/kernel/ga10x_scrub.rs` (`SCRUB_TIMEOUT_US`, comment `stock divergence SD-255`).
- **Status:** open.

### SD-4791: video memory that `gtt=1` put in system pages is refused as a display channel's image

- **Stock:** has no `gtt`: a class 0x40 allocation is framebuffer memory or fails (`video_mem.c`). When a context
  DMA's flags leave the layout on "auto", `instmemCommitContextDma_v03_00` (`disp_inst_mem_0300.c:174-198`) asks the
  HAL, which on Turing reads the allocation's FORMAT attribute (`mem_mgr_tu102_base.c:75-89`).
- **nvdriver:** with `gtt=1` (off by default) an allocation that found no video memory, or one moved out before its
  context DMA was made, can be in system pages and still answers as video memory. `disp_instmem_bind` refuses a
  context DMA over such a grant with `NV_ERR_INVALID_ARGUMENT`, before its layout and alignment checks. A bind made
  before stays.
  Requests marked for display never get such a grant.
- **Why:** on "auto" the bind's system-memory arm describes the image as pitch, and the grant does not keep the
  FORMAT attribute (a Turing+ grant has the generic page kind for pitch and block-linear alike), so a block-linear
  image would be shown as pitch. Whether the bind got that far depended on the pages forming one DMA run, which an
  IOMMU may or may not give. The cost: a lent image of one DMA run whose context DMA names its layout, or is pitch,
  bound before and is refused now.
- **Stock's likely reason:** none needed; its video memory is video memory.
- **Suspect it when:** with `gtt=1` and a full card, a program that shows an image it did not mark for display gets
  `NV_ERR_INVALID_ARGUMENT` from `NV0002_CTRL_CMD_BIND_CONTEXTDMA`.
- **Code:** `src/nvidia/src/rmapi/memory.rs` (`display_readable`), `src/nvidia/kernel/gsp_route.rs`
  (`disp_instmem_bind`, comment `stock divergence SD-4791`).
- **Status:** open. Host-tested only.

### SD-278: an allocation of video memory waits for scrubs without the RM API node's lock

- **Stock:** `vidmemConstruct_IMPL` gets the frames before it takes the GPU lock (620.73.04 `video_mem.c:712-721`), and
  PMA waits there for the scrubber (`scrubCheckAndWaitForSize`, `phys_mem_allocator.c:1065`). The API lock is held for
  writing all that time: class 0x40 asks for the read lock (`resource_list.h:576`), but `apiLockMask` has only
  `RS_API_CTRL` (`system.c:423`), so `serverAllocResourceLookupLockFlags` takes the write lock (`alloc_free.c:1723`).
- **nvdriver:** on a GPU with GSP-RM, `NV_ESC_RM_ALLOC` of class 0x40 waits up to 1 ms under the lock, or 50 us when
  somebody wants it. After that others get the lock. When the scrub has ended the request runs again with its original
  arguments. A handle that the driver picks is the same one, unless another thread of the program was given one
  meanwhile. If another program has taken the memory, the request waits again. A run that starts 2 s or more after the
  first wait began waits under the lock, so that the request cannot lose for ever. Each wait ends after 2 s and then
  fails the request as before (SD-255), so in the worst case the request returns after about 6 s. These still wait under
  the lock: requests through `NV_ESC_RM_VID_HEAP_CONTROL`, memory that the driver allocates for itself (managed memory,
  display, context buffers), a free that needs room in the scrub ring, and every request with `gtt_evict=1`, which may
  move memory of another program each time it runs.
- **Why:** a program that frees and allocates 4 GiB waits about 70 ms for the zeroes on an RTX 4090. Every RM call of
  every other program, the compositor's too, waited with it.
- **Stock's likely reason:** guess: the read lock that the class asks for was meant for this, but it is off by default.
- **Suspect it when:** two programs ask for the last free memory, and the one that asked first gets `NV_ERR_NO_MEMORY`,
  or with `gtt=1` system memory, which is slower and comes without an error; or an allocation takes more than 2 s.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`with_unlocked_scrub_wait`, comment `stock divergence SD-278`),
  `src/nvidia/src/rmapi/gpu.rs` (`ScrubWait`, `grant_video`).
- **Status:** open. Measured on an RTX 4090, 6 driver loads per build: beside a program that allocates and frees 4 GiB in
  a loop, `GPU_GET_ID` waits 0.08 ms at most (96 ms before, stock 131 ms).

### SD-3145: with `lock_park=1` a control waits for GSP-RM without the RM API node's lock

- **Stock:** 580.178.04 runs a control with `RMCTRL_FLAGS_API_LOCK_READONLY` (0x100) or `ROUTE_TO_PHYSICAL` (0x40)
  under its API lock in READ mode (`_rmapiControlGetLockAccess`, `RmRouteToPhysicalLockBypass`). While GSP-RM answers,
  other readers run; an allocation or a free waits.
- **nvdriver:** by default every control except the two clock/perf controls of SD-4864 keeps the one node lock while it
  waits. With the module parameter
  `lock_park=1` a control of the list `PARKED_CONTROLS` keeps it for up to 1 ms, or 50 us when somebody wants it, and
  then gives it to anybody, writers too. After the reply it runs again from the start, with every check made anew, and
  takes the reply in place of sending. The list holds one control, `0x2080a0d1`. A control may join it only if
  stock takes the read lock for it and no host state or kept answer follows its reply. A request is never sent twice:
  when its reply is lost, or its object was freed during the wait, the control fails, also if a new object has the
  handle by then. The file's owner and its access to GPUs are those from before the wait, as in SD-278.
  One request per GPU parks this way; others wait under the lock, as do all ordinarily parked controls on the R620
  firmware interface and with `gtt_evict_mapped=1` (only the two clock/perf controls of SD-4864 wait unlocked there). An
  owed `ECC_NOTIFIER_WRITE_ACK` keeps its eight counted tries, made by the same RPCs, but
  an RPC that runs during the wait makes its try before the waiting control's, not after it.
- **Why:** each Vulkan process sends `0x2080a0d1` ten times a second. On one GA102 it made up 40 % of the time that the
  lock was held (0.67 ms on average, 2 ms at most), and the display tick waited behind it for up to 6.6 ms (#1866).
- **Stock's likely reason:** guess: its reader lock gives the same relief and needs no second run.
- **Suspect it when:** with `lock_park=1` this control fails with an object error although GSP-RM ran it. Another thread
  freed the object during the wait; stock would have made that free wait.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`with_unlocked_control_wait`, comment `stock divergence SD-3145`),
  `src/nvidia/kernel/ga10x_gsp.rs` (`park_send`, `park_over`, `park_collect`), `src/nvidia/src/rmapi/server.rs`
  (`PARKED_CONTROLS`).
- **Status:** open, off by default. The numbers are from an older local version on one RTX 3090, not from this one.

### SD-4864: `PERF_CUDA_LIMIT_SET_CONTROL` and `PERF_BOOST` wait for GSP-RM without the RM API node's lock

- **Stock:** 580.178.04 exports `NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL` (`0x0080_1909`, flags `0x118`,
  `src/nvidia/generated/g_device_nvoc.c:916-921`) and `NV2080_CTRL_CMD_PERF_BOOST` (`0x2080_200a`, flags `0x10318`,
  `src/nvidia/generated/g_subdevice_nvoc.c:6944-6949`). Both carry `RMCTRL_FLAGS_API_LOCK_READONLY` (`0x100`,
  `src/nvidia/inc/kernel/rmapi/control.h:247`). `_rmapiControlGetLockAccess`
  (`src/nvidia/src/kernel/rmapi/control.c:912-941`) selects `LOCK_ACCESS_READ` where supported and `LOCK_ACCESS_WRITE`
  otherwise, so concurrent readers may run while writers (allocations and frees) wait. Both handlers invoke physical
  `Control` synchronously: `deviceCtrlCmdKPerfCudaLimitSetControl_IMPL`
  (`src/nvidia/src/kernel/gpu/perf/kern_cuda_limit.c:116-136`) updates the device refcount and synchronously sends
  `0x0080_2009` on `0 <-> 1` transitions (returning the physical status directly without explicit local rollback), and
  `kperfBoostSet_IMPL` (`src/nvidia/src/kernel/gpu/perf/kern_perf_boost.c:72-94`) synchronously sends `0x2080_0a9a`.
- **nvdriver:** by default on both the 580 MSGQ and 615+/620 GMCAPI transports (including when `gtt_evict_mapped=1`),
  userspace `0x0080_1909` (`0 <-> 1` transitions) and `0x2080_200a` publish their internal GSP-RM RPC into a single
  per-GPU `OwedReply` slot (mutually exclusive with SD-3145's `parked` slot) keyed by a monotonic host ticket and
  absolute submission deadline, then yield `nv_rs_rmapi_lock` while polling. Writers—including allocations and
  frees—are admitted during the wait. Same-object callers, CUDA-limit device/client teardowns, and sleep boost pauses
  (`pause_perf_boosts`) drain and reconcile the in-flight request synchronously in FIFO order before proceeding; a
  subdevice/client `RM_FREE` discards any in-flight `PERF_BOOST` routing entry (so its reply may be captured during
  `FREE` without applying host boost state). An occupied slot falls back synchronously under the lock; kernel RM ops,
  serialized (`CONTROL_FLAG_SERIALIZED`) `0x0080_1909` calls, sleep pause/resume boosts, and teardown disables stay
  synchronous.
  Mapped-eviction `context_ready` publication uses the pre-enable memory handle boundary, per-client submission
  generation ordering (preventing an older enable on another device from overwriting a newer client boundary), and
  validated original object instance, and firmware `NOT_SUPPORTED` on `0x0080_2009` applies the existing native
  fallback once for a still-live validated original object across free, busy, and drained paths.
- **Why:** both controls trigger multi-millisecond P-state/clock transitions in GSP-RM (2–10 ms) and accounted for
  65.3% of >1 ms RM API lock stalls during context churn on desktop GPUs, blocking unrelated RM calls such as
  compositor `GPU_GET_ID` queries and allocations.
- **Stock's likely reason:** guess: its reader/writer API lock lets read-only controls overlap without splitting send
  and completion while keeping frees and allocations serialized against them.
- **Suspect it when:** a concurrent `RM_FREE` of a device, subdevice, or client completes while `0x0080_1909` or
  `0x2080_200a` is in flight (stock would make the free wait), a second `0x0080_1909`/`0x2080_200a` on another object
  runs under the lock because the single per-GPU slot is occupied, or a locked same-object drain blocked on an
  `EVENT_POST_EVENT` with a full ring and failed overflow allocation ends immediately with `INVALID_STATE` (`ENOMEM`).
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`with_unlocked_owed_ctrl`), `src/nvidia/kernel/ga10x_gsp.rs`
  (`start_owed_rm_control`, `poll_owed_ctrl`, `wait_owed_ctrl_ready`, `timeout_owed_ctrl`),
  `src/nvidia/kernel/gsp_route.rs` (`try_start_owed_perf_boost`, `try_start_owed_cuda_limit`, `finish_owed_ctrl`),
  comment `stock divergence SD-4864`.
- **Status:** open, on by default on both 580 and 615+/620 GSP-RM transports.

### SD-79: a DMA segment that is not made of whole pages below 2^64 is refused
- **Stock:** `nv_load_dma_map_scatterlist` (580.178.04 `nv-dma.c:298-324`) reads one address per page from every DMA
  segment and checks neither its alignment nor its end.
- **nvdriver:** `nv_rs_rmapi_dma_span_base` accepts a segment only if it starts on a page and its end fits in 64 bits.
  `nv_rs_rmapi_dma_load_segments` also refuses one that is empty or ends inside a page. A scatterlist with a refused
  segment is unmapped and the pages are mapped one by one; if it had the guard page of SD-26, it is first mapped again
  without that page. A lookup that meets a refused address returns `INVALID_ADDRESS`.
- **Why:** a PTE cannot hold an unaligned address, and a sum that wraps would point the GPU at the wrong memory.
- **Stock's likely reason:** guess: the kernel's DMA API returns page-aligned segments for page-aligned memory, so the
  case does not occur.
- **Suspect it when:** mapping system memory fails with `INVALID_ADDRESS` (0x1e), or an allocation that should have one
  DMA segment is mapped page by page.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_dma_span_base`, `nv_rs_rmapi_dma_load_segments`, comment
  `stock divergence SD-79`).
- **Status:** open.

### SD-52: some UVM page table entries do not have stock's PTE kind
- **Stock**: From Turing on UVM writes GENERIC_MEMORY (6) in every entry of its own, for system, video and peer memory
  (`make_pte_turing`, 580.178.04 `uvm_turing_mmu.c:32-106`; `make_pte_hopper`, `uvm_hopper_mmu.c:174-200`). An
  external mapping gets the kind of its memory object, also through a peer aperture (`nvGpuOpsBuildExternalAllocPtes`,
  `nv_gpu_ops.c:3934-3956`), and only the default kind is translated for the mapping GPU
  (`memmgrGetHwPteKindFromSwPteKind_TU102`, `mem_mgr_tu102.c:524-536`). Pinned user memory records the kind of its
  layout (`os_desc_mem.c`, `memdescSetPteKind`). Channel resources (graphics context buffers) get the kind of their memory
  descriptor, only the default kind translated (`nvGpuOpsGetChannelResourcePtes`, `nv_gpu_ops.c:10818`). Nothing found
  in the source sets one for these buffers, so stock probably writes 0 there (read, not observed). An MMU version 3
  entry (Hopper and later) has four bits for the kind. For a larger one stock writes a valid entry with the low four
  bits: `nvFieldSet32` does not mask the value (`field_desc.h:275`), and the address written later
  (`nv_gpu_ops.c:4012`, then `:4227`) replaces the bits above the field. This is read from the source, not observed.
- **nvdriver**:
  - Integrated UVM writes 6 for channel resources from Turing on. The bridge writes 0 on every GPU, as stock probably
    does.
  - NVOS32 function 27 now records the uncompressed depth/stencil kind for pinned user pages on Turing,
    Ampere and Ada. The mapping GPU still supplies the default for earlier block-linear layouts, other
    architectures and requests with compression. NVOS02 imports and PRIME DMA-BUFs have no explicit layout.
  - Integrated UVM turns the 0xfe of a block linear object of a GPU before Turing into 6 when a Turing or later GPU
    maps it. Stock, and the bridge for the stock `nvidia-uvm.ko`, leave 0xfe.
  - On MMU version 3, integrated UVM rejects a peer video mapping with `NV_ERR_NOT_SUPPORTED` (0x56) before
    removing an overlapping mapping if the translated kind exceeds 0xf. A GB20x mapping GPU also rejects peer
    depth/stencil kinds 1–5 and 0xa–0xe. For system and local video memory a kind above 0xf still produces an
    empty entry and a successful map call, and access faults as unmapped.
  - On a first multi-GPU external map, integrated UVM looks for those layout refusals before publishing
    the first mapping. It stops at an intermediate target if readiness needs a rollback retry, a pin buffer
    allocation or another check that can fail. The scan resumes after that target passes its ordered checks.
    A refusal then unwinds earlier mappings. Other validation failures keep R580’s ordered map and rollback
    behavior. A layout refusal can precede a failure that only surfaces while pinning or installing a mapping.
- **No longer different**: integrated UVM's own entries (managed memory, semaphore pools) had kind 0 also from Turing
  on. `ga10x_kind` now writes 6 there, in MMU versions 2 and 3. External peer mappings now use the same kind selection
  as local mappings, including BAR1 at 4 KiB and 2 MiB. Both UVM paths resolve an explicit generic block-linear
  request on the mapping GPU (0xfe before Turing, 6 from Turing on).
- **Why**: imported pages use the uncompressed Turing selector where the layout is known. The remaining
  differences in integrated UVM come from the leaf writers, which translate kind 0 and Volta's kinds for all
  entries. `from_v2_pte` drops an entry whose kind does not fit to avoid selecting another layout (0x11 would
  become 1, Z16). Peer video mappings check this conversion before writing either a BAR1 or a peer aperture leaf.
  GB20x uses generic kinds for its own depth/stencil allocations (`memmgrChooseKindZ_GB202`,
  `memmgrGetUncompressedKind_GB202`, `memmgrGetCompressedKind_GB202`). The peer has already chosen its layout,
  so the mapping GPU refuses an unsupported kind instead of reinterpreting those bytes. Checking later targets
  before publication avoids quarantining an earlier GPU VA space if a rollback cannot be confirmed.
- **Stock's likely reason**: "NV_MMU_PTE_KIND_PITCH no longer exists" from Turing on (comment in `uvm_turing_mmu.c`).
- **Suspect it when**: a kind violation (Xid 13 "2D KIND Violation") or wrong contents show up for block linear or
  depth access to peer or pinned user memory; integrated UVM and the bridge differ for memory of a Volta that a Turing
  or later GPU maps or for channel resources. A Hopper or later GPU can reject a peer depth/stencil mapping from
  a GPU before Turing or fault on a system memory mapping of that layout despite a successful call.
- **Code**: `src/nvidia/src/uvm/va_space.rs` (`map_external_allocation`, `external_alloc_access`),
  `src/nvidia/kernel/uvm_node.rs` (`external_layout_supported`, `external_leaf_kind`, `map_external`, `map_peer_bar1`),
  `src/nvidia/kernel/uvm_interface_ffi.rs` (`nv_rs_uvm_iface_get_external_alloc_ptes`,
  `nv_rs_uvm_iface_get_channel_resource_ptes`), `src/nvidia/kernel/rmapi_node.rs` (`lookup_memory`,
  `ExternalMemory::external_pte_kind`), `src/nvidia/kernel/gsp_route.rs` (`ga10x_kind`), `src/nvidia/src/uvm/mmu_v3.rs` (`from_v2_pte`).
- **Status**: open.

### SD-82: a GPU VA space with an unconfirmed page table write takes no new mappings
- **Stock**: UVM writes page table entries in a channel push (by CPU only to bootstrap some GPUs, `uvm_mmu_use_cpu`,
  580.178.04 `uvm_mmu.c:268-276`). A push that fails is a channel error, and `uvm_channel_check_errors` makes it a
  global fatal error (`uvm_channel.c:2092-2125`): from then on the UVM ioctls of every process return that error
  (`uvm_api.h:53`, `:92`), and open and mmap fail (`uvm.c:147`, `:763`). So stock does not look at the status when it
  clears the entries of a channel buffer (`uvm_va_range_destroy_channel`, `uvm_va_range.c:537-541`), and the split of
  a 64 KiB entry (`block_gpu_map_big_and_4k`, `uvm_va_block.c:7103`) has no rollback.
- **nvdriver**: Integrated UVM's CPU writes the entries, and a write or clear of a table in video memory can be refused.
  Only the GPU VA space concerned is then held back:
  - A channel resource, global GR context buffer, SKED-reflected range or external mapping whose entries are not
    confirmed clear: the VA space takes no new mapping and no new channel until it is unregistered. Nothing retries the
    clear. From then on, until the GPU is confirmed stopped, no unmap of external memory in that VA space counts as
    confirmed, because the entries may be those of a piece cut off the same mapping: the page tree keeps the memory, and
    `UVM_UNMAP_EXTERNAL` returns `NO_MEMORY`, or the status of its own TLB invalidate if that fails.
  - A 64 KiB split that fails and whose rollback is refused: what is missing (the 64 KiB entry, or the clear of the
    4 KiB entries under it) is recorded and tried again at the next map, bind or unmap. Until it lands and a TLB
    invalidate completes, the VA space takes no new mapping. Until it lands, no other 64 KiB entry of it is split
    either, because only one restore can be recorded.
  - A fresh 4 KiB table whose PDE write failed and whose rollback clear was refused: the unlinked table and its
    populated PTE range are recorded (`PendingOrphanClear`) and retried before the VA space takes new mappings, and
    quarantine clears only after the clear and a checked TLB invalidate both succeed.
  - A TLB invalidate that does not complete after a rollback, an unmap or a channel bind (`flush_rollback_tlb`): the
    next external map, channel map or bind, prefetch or SKED map tries it again, and the VA space takes no new mapping
    until one completes. A managed mmap that maps at once tries it too, unless another task holds the RM API lock,
    which it cannot wait for. A replayable fault is cancelled without trying: its handler holds the state that an
    invalidate needs.
- **Why**: an entry that may still be valid can point at memory that has another owner by now. One refused write does
  not have to stop UVM for every process.
- **Stock's likely reason**: guess: a failed push means that the GPU or its channel is broken, and there is no other way
  to write the entries.
- **Suspect it when**: every later map call for one GPU VA space returns `INVALID_STATE` (0x40), also binding a channel
  (first case), or `NO_MEMORY` (0x51) or `TIMEOUT` (0x65) with memory free (the other cases). In all cases
  replayable faults of the VA space are cancelled, and a managed mmap that maps at once is refused with `BUSY_RETRY`
  (0x03), which the program sees as `EAGAIN`. Or: memory that was mapped as external memory stays allocated after the
  program freed it. When the unmap, or the rollback of a failed map, is not confirmed, the page tree keeps the memory
  pinned until the tree is destroyed, and the unregister of the GPU VA space can return before that.
- **Code**: `src/nvidia/kernel/uvm_node.rs` (`clear_channel_range`, `note_refused_clear`, `PendingBigRestore`, and
  `PendingOrphanClear`, comments `stock divergence SD-82`; `split_64k_if_valid`, `write_pte_4k_batch_converted`,
  `retry_pending_big_restore`, `retry_pending_orphan_clear`, `ensure_ready`, `is_quarantined`,
  `unmap_external_checked`).
- **Status**: open.

### SD-24: the membar WAR is set on client TLB invalidates after most maps, not only on downgrades
- **Stock:** `kgmmuInvalidateTlb_GM107` (`kern_gmmu_gm107.c:230-235`, 620.85.02) calls
  `kgmmuSetTlbInvalidateMembarWarParameters_HAL` for every non-BAR2 PTE downgrade (unmap, permission drop), which
  sets `SYS_MEMBAR_TRUE` and `ACK_GLOBALLY` in `MMU_INVALIDATE` (`kern_gmmu_tu102.c:181-182`). 620.73.04 does so on
  every GPU nvdriver runs under GSP-RM (`g_kern_gmmu_nvoc.c:513-521`; only T234D, T238D and T264D have an empty
  callback). 580.178.04 does it on Turing only (`g_kern_gmmu_nvoc.c:577-585`), but in both the UVM driver sets the same
  two bits in its own invalidates after an unmap, on Ampere and Ada too (`uvm_ampere_host.c:243-251` in 580.178.04).
- **nvdriver:** `Ga10xMem::tlb_invalidate` sets both bits on every GSP-RM GPU (`0x8000_00c1`, or `0x8000_00c3` for
  all PDBs), also for callers that only mapped something. Only the invalidate that ends a complete UVM external map
  leaves them out, as stock's does (`SysmemPageTree::flush_tlb_after_map`), and only while the tree owes no older
  invalidate. BAR1 invalidates on Ampere and later keep the 580.178.04 form without the bits, although 620.73.04 sets
  them for a BAR1 unmap too: BAR1 maps no system memory, so a late write there cannot land in pages that went back to
  the kernel.
- **Why:** without the barrier, an engine write already translated through a dropped entry can land after the pages
  go back to the kernel. That is the leading suspect for the 2026-12-17 memory corruption, which showed
  up once the PAT pool no longer held freed WC/UC pages back. Setting the bits on upgrades too costs a little
  latency and is never wrong.
- **Stock's likely reason:** guess: it skips the system membar on upgrades because nothing in flight can be using a mapping
  that does not exist yet.
- **Suspect it when:** map-heavy workloads other than UVM external maps (RM maps, managed memory) have noticeably
  higher latency than stock. The fix is `Ga10xMem::tlb_invalidate_with` from callers that only added entries.
- **Code:** `src/nvidia/src/gpu/ga10x_gsp.rs` (`VfTlbInvalidate::MEMBAR_WAR`), `src/nvidia/kernel/ga10x_mem.rs`
  (`tlb_invalidate`), `src/nvidia/kernel/uvm_node.rs` (`flush_tlb_after_map`).
- **Status:** open.

### SD-25: some families do not evict the L2 when GPU-cached sysmem is freed or unmapped
- **Stock:** `memdescFlushGpuCaches` (`mem_desc.c:1775-1790`, 620.85.02) runs `kmemsysCacheOp_HAL(.., FB_CACHE_EVICT)`
  before a GPU-cacheable system-memory free. Up to Ada that is `kmemsysCacheOp_GM200`: sysmembar, then
  `NV_UFLUSH_L2_FLUSH_DIRTY` and `L2_SYSMEM_INVALIDATE` (VF 0xf00 from Turing on), each polled.
  Hopper and later use `kmemsysCacheOp_GH100`. From Ampere on, an unmap of system memory mapped through the L2 does the
  same (`kmemsysNeedInvalidateGpuCacheOnUnmap_T194`): RM after the TLB invalidate (`dmaFreeMapping_GM107`), UVM with a
  host method before it clears the PTEs (`uvm_ext_gpu_map_destroy`, 580.178.04 `uvm_map_external.c:1279-1295`).
  Turing evicts when it maps instead (`kmemsysNeedInvalidateGpuCacheOnMap_GV100`).
- **nvdriver:** `Ga10xGpu::evict_sysmem_from_l2` does the GM200 sequence on Turing, Ampere and Ada, and GB20x has
  its own sequence (`gb20x_evict_sysmem`, #1835). Maxwell, Pascal and Volta evict through the live engine (SD-70).
  Hopper (GH100) and GB10x still do nothing. Before these, no family did anything (the hook only counted).
  Unmaps evict on Ampere and Ada only, on both paths with the registers and after the TLB invalidate completed. The
  map on Turing does not evict yet. Stock's RM has a flag per mapping. Here an RM unmap looks at the first page in each
  2 MiB, and a memory mapper's unmap, the free of a range (`unsparsify_range`) or of a VA space at none: once a GPU has
  had such a mapping, a mapper's unmap, a freed range with a 4 KiB page table and a freed VA space evict even without
  one.
- **Why:** the GH100 sequence was not derived for this change. After the TLB invalidate no engine can bring a line back.
- **Stock's likely reason:** guess: a dirty L2 line of a freed page would be written back after the page is reused.
- **Suspect it when:** memory corruption after GPU-cacheable sysmem frees on Hopper or GB10x GPUs, or old data read
  through a new mapping of system memory on Turing, Hopper and later.
- **Code:** `src/nvidia/kernel/rmapi_memory.rs` (`flush_gpu_cache`), `src/nvidia/kernel/ga10x.rs`
  (`evict_sysmem_from_l2`, `invalidate_l2_after_unmap`, `settle_unmaps`), `src/nvidia/kernel/ga10x_mem.rs`
  (`unmap4k_range_seen`, `unsparsify_range`), `src/nvidia/kernel/gsp_route.rs` (`exec_mm_op`),
  `src/nvidia/src/gpu/ga10x_gsp.rs` (`pre_hopper_evict_sysmem`).
- **Status:** open (Turing maps, Hopper and later).

### SD-34: a CPU mmap places a dma-buf export into BAR1 and holds it
- **Stock:** on a GPU without static BAR1 (`kbusIsStaticBar1Enabled` false) only `nv_dma_buf_map` places an export
  into BAR1 (580.178.04 `nv-dmabuf.c:1089-1096`), and the last unmap releases it. `nv_dma_buf_mmap` (`:1230`) maps
  whatever an importer's map left placed; with nothing placed it fails with `-EINVAL` ("Could not find first map
  page"). A VMA does not keep the placement. A failed importer map reaches the importer as `-ENOMEM`.
- **nvdriver:** the first importer map or the first CPU mmap places the export, each map and each VMA holds the
  placement, and the last of them releases it. A failure says why: `-ENOSPC` for a full dynamic window, `-ENOMEM` for
  host memory, `-ENODEV` once the runtime or GPU is gone.
- **Why:** a CPU mapping has to work without an importer, and must not outlive the BAR1 range it points to.
- **Stock's likely reason:** guess: mmap of such an export was added for the static BAR1 case.
- **Suspect it when:** BAR1 stays in use while no importer has the buffer mapped (a VMA still holds it), or an mmap
  that fails on stock works here.
- **Code:** `kernel-open/nvidia/dmabuf_p2p.c` (`nv_rs_dmabuf_bar1_get_locked`, `nv_rs_dmabuf_mmap`).
- **Status:** open.

### SD-45: a doubtful PCIe path to a dma-buf importer is a warning, not a refusal
- **Stock:** 580.178.04 refuses a PCI importer on three chipsets (Grace TH500, Ampere Altra and AmpereOne,
  `osinit.c:1857-1871`), unless it shares an upstream bridge with the GPU; it skips the check for passed-through GPUs
  and on coherent platforms, and `NVreg_GrdmaPciTopoCheckOverride` overrides it (`nv-dmabuf.c:1042`,
  `nv-pci.c:2156-2195`). From 615 on RM's chipset table decides instead (620.85.02 `osinit.c:2051-2056`,
  `chipset_pcie.c` `pciePeerAccessCaps`), and a chipset it does not list is refused.
- **nvdriver:** warns when `pci_p2pdma_distance()` finds no supported path, and allows the importer. `1` allows without
  the warning, `2` refuses all, with `-EOPNOTSUPP` like the neighbouring checks where stock returns `-ENOTSUPP`. That
  includes coherent platforms, where stock allows the importer before it reads the override (`nv-pci.c:2161-2168`).
- **Why:** the kernel's list leaves out platforms that work and that stock allows, most Intel desktops among them, so
  refusing would break them. The warning names the likely cause where data does get lost. nvdriver does not identify
  the chipset the way RM does.
- **Stock's likely reason:** `osinit.c` says it: these chipsets are incapable of PCIe peer-to-peer.
- **Suspect it when:** an importer on such an ARM server attaches here, is refused on stock, and its data is wrong.
  dmesg: `dma-buf: the kernel does not list the PCIe path`. The line is missing on a kernel without
  `CONFIG_PCI_P2PDMA` and for an importer that is not a PCI device.
- **Code:** `kernel-open/nvidia/dmabuf_p2p.c` (`nv_rs_dmabuf_topology_allowed`).
- **Status:** open.

### SD-5159: a pre-GSP GV100 dma-buf export is placed in the runtime's BAR1 identity window at export time
- **Stock:** GV100 has no static BAR1. `kbusEnableStaticBar1Mapping` is bound to TU102 and later, and GV100 gets the
  stub (580.178.04 `generated/g_kern_bus_nvoc.c:1024-1033`). So `rm_dma_buf_get_client_and_device` reports no static
  physical addresses for a GV100 export (`osapi.c:5948-5951`). The export holds no BAR1 range. Each importer map places
  it in BAR1 (`nv-dmabuf.c:1089-1096`, `rm_dma_buf_map_mem_handle`), and the last unmap releases it (see SD-34).
- **nvdriver:** on a board whose BAR1 covers VRAM, the pre-GSP GV100 runtime keeps a BAR1 identity window (VRAM `P`
  at BAR1 `bar1_identity_base + P`). `nv_rs_rmapi_resolve_dmabuf_object` resolves the export against that window when
  the export is created, as stock does for a static BAR1 GPU. Such a board has no dynamic BAR1, so memory above the
  window is refused with `NOT_SUPPORTED`. A small-BAR1 board has no identity window: the whole export goes to the
  dynamic BAR1 window at export time, which must be live, or the export is refused with `NOT_SUPPORTED`. When the
  runtime stops, its exports are revoked together with the dynamic BAR1 pins. With no GV100 runtime up, the resolver
  refuses the export with `NOT_SUPPORTED`. If the window the export uses is gone when the dma-buf is created or
  appended to, the exporter refuses it with `-ENODEV`, which the RM ioctl returns as `NV_ERR_INVALID_STATE`. Maxwell
  and Pascal exports stay refused with `NOT_SUPPORTED`.
- **Why:** the runtime already maps VRAM 1:1 into BAR1, so the export needs no BAR1 mapping of its own. It cannot
  outlive the window, because the window goes away with the runtime.
- **Stock's likely reason:** guess: without a static BAR1 mapping on Volta, stock has to map BAR1 on demand, and the
  importer map is the first point where a BAR1 range is needed.
- **Suspect it when:** a GV100 dma-buf importer reads wrong data at an offset near `bar1_identity_base`, exports of
  memory above the window fail or use dynamic BAR1 while nothing has them mapped, or an importer gets `-ENODEV` after
  the GV100 runtime stopped or restarted.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`nv_rs_rmapi_resolve_dmabuf_object`, `resolve_dmabuf_bar1_ranges_with`),
  `kernel-open/nvidia/dmabuf_p2p.c` (`nv_rs_dmabuf_matches_revoke`, `nv_rs_dmabuf_runtime_static_live`), comment
  `stock divergence SD-5159`.
- **Status:** open. The host tests cover the offsets and the revoke. Not run on GV100 hardware.

### SD-5488: opt-in GV100 PCIe peer mappings through the owner's BAR1 window instead of the P2P mailbox
- **Stock:** a GV100 PCIe peer mapping uses the peer aperture (`NV_MMU_VER2_PTE_APERTURE_PEER_MEMORY` with a peer id),
  and the `NV50_P2P` object programs the PCIe P2P mailbox between the two GPUs (580.178.04 `_nv049876rm` ->
  `kbusCreateP2PMappingForMailbox` `_nv039348rm` -> `_nv039581rm`, `_nv018646rm`, `_nv018649rm`, `_nv039666rm`; the
  mailbox registers at `0x139040..0x13906c` and `0x1392fc..0x139300`). nvdriver does the same by default
  (`setup_p2p_mailbox`).
- **nvdriver:** with `v100_bar1_p2p=1`, for a pair of two GV100s that the PCIe P2P policy allows (`force_p2p`, the
  Intel root-port guard SD-5181, no translating IOMMU) and that has no active NVLink either way, the integrated UVM maps
  peer video memory as system-memory non-coherent PTEs to the owner's BAR1 identity window (`bar1_p2p_bus_base`,
  up to `bar1_identity_bytes`), 2 MiB where aligned, the same route as a GA10x pair (`pcie_peer_bar1`). Memory outside
  the window keeps the peer aperture and the mailbox. The default `0` is stock. The UVM bridge path
  (`uvm_interface_ffi.rs`) always uses the peer aperture. The parameter is read once at load and changes no register.
- **Why:** two V100-PCIE-16GB in a VFIO guest on a c4130 (both behind one PLX 8796 switch with ACS on, so peer traffic
  goes up to the Broadwell-EP root port and back) copied at 3.5-4.9 GB/s peer to peer, against 11.7 GB/s D2H on the
  same link. The BAR1 route takes the mailbox out of that path, so a run with and without it tells whether the mailbox
  is the limit.
- **Stock's likely reason:** guess: the mailbox turns a peer read into posted writes from the owner, so no non-posted
  read has to cross a root complex. Many root complexes of that era forward P2P reads slowly or not at all.
- **Suspect it when:** with `v100_bar1_p2p=1`, peer reads (`cuda-p2p-cyclic-read-stress`, a kernel loading peer
  memory) are slow, return `0xffffffff`, or the root port logs an AER completion timeout; a peer copy is wrong for an
  allocation with a compressed kind (the identity window maps kind 0); or data near the top of VRAM (outside the
  window) behaves differently from the rest.
- **Code:** `src/nvidia/src/rmapi/system.rs` (`GpuTable::v100_bar1_p2p_pair`), `src/nvidia/kernel/gsp_route.rs`
  (`pcie_peer_bar1`), `src/nvidia/kernel/rmapi_node.rs` (`v100_bar1_p2p_pair`, `nv_rs_rmapi_set_v100_bar1_p2p`),
  `kernel-open/nvidia/rmapi_node.c` (`v100_bar1_p2p`), comment `stock divergence SD-5488`.
- **Status:** open, opt-in. Host tests cover the pair selection. Not yet measured on GV100 hardware.

### SD-108: GA10x page tables of a client VA space are freed only when the operation itself shows them empty
- **Stock:** the MMU walker (`libraries/mmu/mmu_walk.c`) keeps the state of every entry of each page-table instance in
  CPU memory (`pStateTracker`, `mmuWalkSetEntryState`) and counts its valid, sparse, reserved and hybrid entries. After
  an unmap, sparsify or unsparsify it calls `_mmuWalkPdeRelease` on the entries it changed, and that frees every
  sub-level whose counts reached zero and writes the parent entry invalid (or sparse). A table that holds nothing does
  not outlive the operation that emptied it, unless its entries are reserved: a virtual allocation that is neither lazy
  nor externally managed pins its page tables (`gvaspaceAlloc` -> `mmuWalkReserveEntries`) until it is freed
  (`mmuWalkReleaseEntries`).
- **nvdriver:** keeps no per-entry state; it frees a table only when the operation that changes it writes every entry
  that could hold something, so it needs no read to know the table is empty. Only tables in the VA space's list are
  freed; a table outside it is kept and its entries are written as before.
  - A 2 MiB slot an unmap (`unmap4k_range_opt`, invalid fill) or a sparse free (`unsparsify_range`) covers whole: its
    Big and Small page tables are freed and the PD0 entry cleared. An unmap that puts sparse entries back keeps them,
    as stock does (their entries are sparse).
  - A 512 MiB region such an unmap or free covers whole: when every slot ended up empty, the PD0 table is freed too
    and the 512 MiB entry cleared. A sparse or kept slot keeps the PD0 table and the entry.
  - A sparse reservation (`sparsify_range`) over a whole region whose PD0 table holds only empty or sparse slots (left
    by an earlier free that covered part of the region) writes the 512 MiB entry sparse and frees the table: the end
    state stock reaches, one operation later.

  Every other table stays until it is next covered that way or the VA space is destroyed: a page table an unmap or
  free covers only in part (a Small or Big page table with other pages mapped, or a slot at a range's end), and the PD0
  table of a region the operation covers only in part. Nvdriver reserves no page tables for a virtual allocation
  (`reserve_page_tables` does nothing), so it frees at the unmap where stock keeps a non-lazy allocation's tables until
  the allocation is freed.

  Freed tables stay allocated until the caller has flushed FB and invalidated the TLB (`retire_detached_tables`).
  When that fails they stay allocated until a later sparse reservation or free, unmap (also of a context buffer,
  `unmap_ctx_bufs`), or DMA map or unmap (`sync_dma_vas`) of the same VA space flushes and invalidates successfully
  and calls `retire_detached_tables`, or until the VA space is freed; until then they count as retained video memory.
  The unmap of GR context buffers invalidates every VA space, so it settles the tables of all of them.
- **Why:** knowing that a partly covered table is empty needs either its entries read back over BAR1 or a CPU copy
  of every entry's state. The read costs about 0.75 µs a word in a block: 384 µs for a Small page table or a PD0 table
  (512 words), 24 µs for a Big page table, against about 6 µs of reads for a 4 KiB unmap today; read at each partial
  sparse free (about 20,400 regions in the #2526 CTS run), it would add up to about 8 s. A CPU copy would have to be
  kept right by each of the about 44 places that write a client v2 table, and one that is missed frees a table that
  still maps pages.
- **Stock's likely reason:** guess: it keeps video memory free and lets a later reservation over the region be a single
  entry.
- **Suspect it when:** kernel-side video memory (`kernel-side video memory: peak, in use at teardown` at unload)
  grows with a workload that maps and unmaps small ranges without freeing its reservations, or a sparse reservation
  or free over a region that was mapped in part before is much slower than over a fresh one, or a mapping made again
  after an unmap fails with `NO_MEMORY` where stock keeps the reserved tables.
- **Code:** `src/nvidia/kernel/ga10x_mem.rs` (`unmap4k_range_opt`, `sparsify_range`, `unsparsify_range`,
  `release_slot`, `release_pd0`, `detach_vas_page`, `retire_detached_tables`), `src/nvidia/kernel/gsp_route.rs`
  (`sync_dma_vas`, `pre_unmap_memory_dma`, `ga10x_unmap_root`, the sparse reservation and its free).
- **Status:** open.

### SD-149: GA10x MMU v2 walks read the PD0 entries they need back from video memory
- **Stock:** the CPU-RM's walker reads no page-table entry from the GPU (580.178.04 and 620.85.02,
  `libraries/mmu/mmu_walk*.c`): what each entry holds and which sub-level tables exist is in CPU memory (SD-108). A
  sparse free (`_gvaspaceInternalFree` -> `mmuWalkUnmap`, `mmuWalkReleaseEntries`) writes the range's entries, flushes
  once (`kbusFlushSingle_GV100`: one `MEM_RD32` through a CPU mapping of video memory) and invalidates the TLB once
  (`kgmmuInvalidateTlb_GM107`: a read of `NV_VIRTUAL_FUNCTION_PRIV_MMU_INVALIDATE` for one pending, three writes, the
  poll). Three uncached reads in all.
- **nvdriver:** keeps the address of the PD0 table of recently walked 512 MiB regions (`pd0_cache`) but nothing below.
  A walk reads each 2 MiB slot it visits (the PD0 entry's two words; with the slot's 64 KiB entry where a range's end
  cuts a 64 KiB page) through the BAR1 window, once per call: a free of a 64 KiB sparse range into which video memory
  was mapped (the Vulkan CTS `memory.allocation` shape) reads 2 words, then flushes and invalidates as stock does. Five
  uncached reads in all; each read of a word through the window is one 8-byte read on a 64-bit kernel
  (`nv_rs_pci_bar1_wc_read64`). Maps, unmaps and sparse reservations read the slots they visit the same way.
- **Why:** a CPU copy of the entries would have to be kept right by every place that writes a client v2 table, and one
  that is missed writes through a stale table address (SD-108's reason).
- **Stock's likely reason:** its walker needs the per-entry state anyway, to count entries and free tables.
- **Suspect it when:** page-table operations cost more than stock's by a few uncached reads each on a link where those
  are slow (Thunderbolt: about 3 µs a read), or an entry written by something other than `Ga10xMem` is acted on.
- **Code:** `Pd0Slots::get`, `unsparsify_range`, `unmap4k_range_seen`, `sparsify_range`, `prepare_small_pt_seen` in
  `src/nvidia/kernel/ga10x_mem.rs`; the free's bus accesses are pinned by
  `a_sparse_free_of_the_vulkan_cts_shape_makes_these_bus_accesses_v2` and
  `sparse_virtual_free_flushes_and_invalidates_once` (`gsp_route.rs`).
- **Status:** open.

### SD-109: GA10x-route video memory asked for optional compression is allocated uncompressed
- **Stock:** on Turing and later the CPU-RM grants a vidmem request with `NVOS32_ATTR_COMPR_ANY` a compressible PTE kind
  (`memmgrAllocHal_GM107`, `memmgrChooseKind_TU102`, `kmemsysAllocComprResources_KERNEL`: `GENERIC_MEMORY_COMPRESSIBLE`
  0x08, `COMPR_REQUIRED` and `ZBC_PREFER_ZBC` written back) and scrubs it with a compressible kind
  (`memmgrGetPteKindForScrubber_TU102`, kind 0x09), through CeUtils in virtual mode when comptags are 1:1
  (`memmgrInitCeUtils_IMPL`), so the CE memset also clears the compression bits. Observed [O]: stock
  620.85.02 on an RTX 3090 answers the Vulkan video images' `NVOS32_FUNCTION_ALLOC_SIZE` (flags 0xc10d, attr
  0x01002000, attr2 0x4) with attr 0x11001000, attr2 0x6, format 0x08.
- **nvdriver:** with `ga10x_gsp=1` the asynchronous scrubber (`ga10x_scrub`) is up, so client video allocations
  (class 0x40) come back as clean grants (`ScrubGrant::Clean`). `Bound::video_memory`'s clean branch
  (`clean_grant_compr`, `downgrade_compressible`) rewrites a compressible kind to the uncompressed one, because that
  scrubber zeroes through the physical aperture and leaves the compression bits alone: attr 0x11000000
  (`COMPR_NONE`), attr2 0x5 (`ZBC_PREFER_NO_ZBC`), format 0x06. `COMPR_REQUIRED` fails with NOT_SUPPORTED. When the
  scrubber is down, the synchronous path does the same: `scrub_video_memory_for_kind` refuses the compressible kind
  and `video_memory` downgrades. The GSP-RM sessions of `gsp_bringup` keep compression when their scrubber has a BAR1
  scratch window.
- **Why:** there is no compression-aware scrub on that route; a compressible surface zeroed with an uncompressed kind
  could read back stale compressed data.
- **Stock's likely reason:** guess: memory bandwidth, and ZBC fast clears, which need a compressible surface.
- **Suspect it when:** a graphics or video workload passes on stock and fails or runs slower here, and the capture
  shows `COMPR_ANY` allocations answered with format 0x06 instead of 0x08 (for example #2518, Vulkan encode QP
  feedback, where this is the only allocation-level difference before the first failing query; not confirmed as the
  cause).
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`Bound::video_memory`, `clean_grant_compr`, `downgrade_compressible`),
  `src/nvidia/kernel/rmapi_engine.rs` (`scrub_video_memory_for_kind`).
- **Status:** open.

### SD-112: a double-bit memory error on GV100 is reported once a second, without its address
- **Stock:** the FBPA ECC interrupt service `_nv044644rm` prints Xid 48 and Xid 171 with physical address, partition and
  subpartition (`0x478588`, `0x4785cb`), if the address differs from the last one printed for the GPU (`0x478553`).
- **nvdriver:** the 1 Hz runtime tick prints one Xid 48 line per poll, without an address and without Xid 171. It lists
  each `partition/subpartition` whose count is above its last readable value (physical partition numbers, as in stock).
  Sampling starts before any startup memory-clock raise. An unreadable subpartition keeps its previous count.
  A second startup sample fills baselines that are still unknown. A first readable count
  establishes a baseline without Xid 48 or clock backoff.
- **Why:** there is no FBPA interrupt service here, and the address words are not read. `nvdriver-tune` lowers the memory
  clock once per Xid 48 line, so one poll must not print several.
- **Stock's likely reason:** guess: the address is needed to retire the page.
- **Suspect it when:** a script finds no `physAddr` or no Xid 171, or a line comes late or lists several places.
- **Code:** `src/nvidia/src/gpu/hbm_clock.rs` (`take_dbe_increases`), `kernel-open/nvidia/gpu_owner.c`
  (`nv_rs_ecc_dbe_xid_log`), called from `src/nvidia/kernel/pmu_bringup.rs`.
- **Status:** open.

### SD-5459: experimental V100 DBI workaround for a single PCI device
See the [V100-SXM2 field report](FIELD-REPORT-v100-sxm2-dbi.md) for measurements and usage.

- **Stock:** SD-112 documents stock ECC reporting. No stock equivalent of this sequence is known.
- **nvdriver:** default off. Set `v100_disable_dbi=0000:61:00.0` using the exact target BDF,
  independently of `pci_target`. Only 10de:1db1 with subsystem 10de:1212 matches.
  Use `runtime_engines=1` and `v100_hbm_ndiv=0`. After WPR setup and before GR activation,
  check the 16 GiB layout, GR size, register values and all 32 ECC counters. Within the SD-193
  traffic stop/resume sequence, write zero to 0x9a0300 then 0x9a0594, waiting 1000 PTIMER units
  after each. Verify readbacks and ECC before continuing. Submit at most once per module load.
  Subsequent runtime starts verify the post-write state. A failed trial or failed verification
  blocks later starts before HBM clock setup. A failure after submission also inhibits clock
  restoration in the current session.
- **Why:** a V100-SXM2 showed data-dependent byte inversions and DBEs on 3/1. In the experimental
  driver, the paired writes passed the mixed-pattern trial on two boots. DBI semantics are inferred.
  Changing 0x9a0300 alone produced silent corruption, including all FF reading as zero.
- **Stock's likely reason:** unknown. Changing live memory settings risks hangs and data loss.
- **Suspect it when:** bringup note 44424900 precedes the sequence, 44424901 records success,
  and 444249ff records a failed stage or register. No automatic rollback. Reboot after testing.
- **Code:** `nv_rs_v100_disable_dbi`, `v100_dbi_workaround`, `V100_DBI_SEQUENCE`.
- **Status:** experimental. Verify data independently even when ECC counters stay at zero.

### SD-120: the memory error counts of a GV100 are read, but never cleared
- **Stock:** `_nv044644rm` reads each count as a 32-bit word. When its overflow bit is set in the status word (bit 17
  single-bit, 18 double-bit), it adds 2^32 (`4787b4`, `478639`) and writes the status word back. `_nv044537rm` writes
  `0x60006` to the status words and 0 to the counts; the recorded first open of stock does the same.
- **nvdriver:** writes none of them. A count is the word, plus 2^32 while its overflow bit is set. That bit stays set,
  so a second overflow makes the count fall by 2^32 without reporting a rise on that poll. Later increases compare with
  the new reading. The NVML counts are tracked with independent per-subpartition baselines, so each subpartition stays or falls
  to its new reading if smaller (too low, never too high), and an already-established subpartition preserves its runtime
  delta even on a poll where a previously unreadable sibling subpartition is first observed and baselined at 0 (matching
  stock's per-subpartition session start without exposing pre-start errors). Counts from before the start are only in
  the Xid 48 totals.
- **Why:** the poll only reads, and what a write to the status word does has not been tested on a card.
- **Stock's likely reason:** guess: it clears the interrupt with the same write, and starts each session at 0.
- **Suspect it when:** the first Xid 48 total is larger than its `delta`, a total is above 4.29 billion, or NVML counts fall.
- **Code:** `fbpa_ecc_count` in `src/nvidia/src/gpu/hbm_clock.rs`, `LiveEccState::update_from_snapshot` in `rmapi/gpu.rs`.
- **Status:** open.

### SD-125: some of the GV100 driver's own memory can lie on a retired page
- **Stock:** `_nv043851rm` loads the list while it builds the heap (`4d060c`), gives it to the page allocator (`4d0720`)
  and allocates each other listed page inside the heap at its address (`4d07b8`, `_nv035539rm`; not if `_nv031447rm`
  counts several GPUs, probably linked ones). A page that cannot be allocated is logged and left out (`72de20`).
- **nvdriver:** the client heap and the runtime window (`alloc_vram`, `alloc_vram_pt_tracked`, `alloc_pt_page`) go around
  the pages. Two places do not: the top 48 MiB, laid out at the first open before the list is read (`compute_placement`:
  WPR, PMU, BAR1 and BAR2 memory; `nvenc_ucode_vram`: the NVENC image at a fixed address), and the UVM bridge window
  (`uvm_pma_window=1`), handed out without a look at the list. On Maxwell and Pascal only the client heap has the list.
- **Why:** the first-open layout has few free ranges and needs consecutive BAR1 pages; the bridge window is off by default.
- **Stock's likely reason:** guess: one heap serves clients and driver, so one reservation covers both.
- **Suspect it when:** a board with retired pages fails its first open, or has BAR1, BAR2 or PMU faults or double-bit
  errors in the top 48 MiB, or a UVM bridge client gets a retired page.
- **Code:** `src/nvidia/src/mmu/vram.rs` (`RetiredPages`, `uvm_pma_layout`), `src/nvidia/src/mmu/placement.rs`
  (`InternalHeap`), `apply_gv100_retired_pages` in `src/nvidia/kernel/rmapi_node.rs`, `nvenc_ucode_vram` in `pmu_bringup.rs`.
- **Status:** open.

### SD-177: a GA10x GPU's kernel-side area is larger than stock's reserved heap, so its free video memory reads lower
- **Stock:** the CPU-RM splits GSP-RM's usable regions into its reserved memory (`memmgrPreInitReservedMemory_GM107`,
  0x30000 with a display), its reserved heap (`memmgrCalcReservedFbSpaceHal_GM107`, 620.85.02 `mem_mgr_gm107.c`
  1714-1900: 1 MiB circular buffer, 2 MiB USERD, 448 KiB runlists, 4 KiB and 64 KiB page PTEs for the whole usable
  FB, 32 MiB of contexts and 7 MiB for CeUtils (`memmgrGetMaxContextSize_TU102`/`_GA100`), 1 MiB for UVM and the
  register access map; `fb_heap_gmc::reserved_heap`) and PMA, the rest. Page tables and RM context buffers come from
  the reserved heap, client memory from PMA. `HEAP_SIZE` is `pmaGetTotalMemory` and `HEAP_FREE` `pmaGetFreeMemory`
  (`kern_mem_sys_ctrl.c` 423, 498, `memmgrGetHeapFreeBytes_IMPL`), and RUSD's `pmaMemoryInfo` holds the same.
  620.85.02's Vulkan driver gives the device-local heap a budget of `HEAP_FREE` plus the process's own usage
  (`libnvidia-glcore.so.620.85.02` at `0xe07860`, the `VkPhysicalDeviceMemoryBudgetPropertiesEXT` filler: RUSD
  `freePmaMemory` at `0xe07b30`, else `0x20801301` index `0x16` at `0xe07a31`, KiB << 10, plus the usage at
  `0xe07a4f`). On an idle RTX 3090 stock reports a budget of 0x5e46e0000 [O].
- **nvdriver:** `plan_internal_vram_split` places the kernel pool at the bottom of GSP-RM's heap when the BAR1 and
  client-space checks allow it, otherwise at the top. Its headroom on a GPU whose stock reserved heap is modeled
  (Ampere and Ada, `fb_heap_gmc::stock_extra_context`, with GSP-RM's user register access map) is that reserved heap
  (`fb_heap_gmc::reserved_heap` for GSP-RM's heap); elsewhere, and for a desktop with the whole heap behind BAR1, it is
  sized for a number of GR context sets plus `heap / 512` of page tables. The desktop keeps that larger size even
  where stock's reserve is known: the area also holds every client's page tables, instance blocks and USERD, which
  cannot use a lent client-heap chunk (SD-102), and with stock's reserve a desktop's graphics clients filled it (48
  `vkcube` under gamescope on an 8 GiB AD107 laptop: page-table pages refused, the compositor faulted). On top of it the pool holds what only it
  holds: the GR global buffers, BAR1 page tables, display instance memory and a margin. `HEAP_FREE` and
  `freePmaMemory` are the client heap (`[client_base, client_last]`) less what clients hold (`gsp_route::heap_info`).
  On the measured RTX 3090 (580 GSP-RM heap `[0x6040000, 0x5efadffff]`, 256 MiB BAR1, no decoded region table, so
  `HEAP_SIZE` is the client heap too), bottom placement would leave less than 128 MiB of BAR1 for clients, so the pool
  is at the top: 106 MiB, the modeled reserved heap 0x5e40000 (the stock value [O]) plus 0x9f5000 of GR global
  buffers and their access maps, 12 KiB of BAR1 tables and 128 KiB of display and scrubber, rounded to 2 MiB. Before,
  sized for 40 context sets of 0x1ad000 plus `heap / 512`, it was 126 MiB, and the idle Vulkan budget was 0x2f71000
  below stock's: 0x2070000 of larger carve, 0x451000 held by our clients and 0xab0000 by which stock's 620 GSP-RM heap
  less its idle PMA use is larger than our 580 GSP-RM heap. The carve is now 0x6a00000 against stock's 0x30000 +
  0x5e40000. Contexts past what the pool holds take client-heap chunks (SD-102), which then count as used.
  On the display-enabled RTX 4090 (0x2684) with 580 GSP-RM, a successful access-map query also lets
  `record_ad102_580_total` derive the CPU-RM PMA total from the static heap. On the measured 32 GiB BAR1
  board the 580.178.04 NVIDIA open kernel module reports 25,250,627,584 bytes through CUDA [O]. The
  client extent is 202 MiB smaller [HW]. The difference stays unavailable for allocation and does not
  count as a new static BAR1 mapping. The observed idle 1 MiB BAR1 usage difference remains.
  `FB_STATS_GET` (`0x2080132f`, 615+) reports stock's reservations, computed as the CPU-RM computes them, not the
  pool's larger size. The pool keeps no owner per buffer, so what it has in use is one block of the last, unknown
  owner in `cpuFbInfo.fbBlockInfo`, where stock lists its buffers by owner, and `reservedHeapFree` is stock's reserved
  heap less that use, 0 once the pool holds more.
- **Why:** the area holds the kernel side's page tables, instance blocks, USERD and context buffers in one bitmap
  allocator sized before any client exists; the context headroom is a fixed number of sets (SD-102 lends client-heap
  chunks when it is not enough). The memory is really withheld from clients, so reporting stock's larger free value
  would promise allocations the client heap cannot make.
- **Stock's likely reason:** not applicable (stock sizes one reserved heap by formula and grows nothing from PMA).
- **Suspect it when:** the Vulkan device-local budget, CUDA's free memory or `HEAP_FREE` of a GA10x GPU is more than
  about 12 MiB plus the GSP-RM heap difference below stock's at idle, nvidia-smi's "Reserved" is higher than stock's
  by more than that, a context-heavy workload lends chunks (SD-102) sooner than before, or a tool reads the CPU-RM's
  video memory by owner.
- **Code:** `src/nvidia/src/gpu/ga10x_gsp.rs` (`plan_internal_vram_split`), `src/nvidia/src/gpu/fb_heap_gmc.rs`
  (`stock_extra_context`, `reserved_heap`, `FbStats`), `src/nvidia/kernel/ga10x.rs` (`stock_reserved_heap`),
  `src/nvidia/kernel/ga10x_mem.rs` (`fb_stats`), `src/nvidia/kernel/gsp_route.rs` (`heap_info`), comments
  `stock divergence SD-177`.
- **Status:** open.

### SD-1964: KMS memory gets BAR1 on first CPU use and keeps it until free
- **Stock:** nvidia-drm maps dumb buffers up front at creation (`nv_drm_dumb_create`: "Always map dumb buffer
  memory up front", 580.178.04 `nvidia-drm-gem-nvkms-memory.c:373-381`); other NVKMS memory is CPU-mapped through `mapMemory`
  when a mapping is requested and unmapped with it.
- **nvdriver:** a userspace dumb buffer comes from the static BAR1 window (`NV_RS_KMS_ALLOC_STATIC_BAR1`). If that has
  no room, or the GPU has none, it is any video memory, mapped through the dynamic window at creation, and system
  memory when that fails. If RM has no video memory left, creation can still succeed with system memory that display
  cannot show before C97E: the commit fails with -EINVAL if the buffer has no ContextDma, and passes if it has one,
  but then display refuses the window update (SD-1964d). For in-kernel clients see SD-241. Other memory takes no dynamic BAR1 in `kms_alloc_memory` or at import:
  `kms_map_bar1` (ops `map_bar1`) maps on the first drm mmap, prime fence context, or
  mmap or attach of the exported dma-buf (the export itself takes none). Every mapping stays until the
  memory is freed, except that a suspend or a runtime teardown revokes the dynamic ones for good.
  Between that and the restore a first mapping fails with -ENODEV, or with a static address stays suspended. A lost
  GPU revokes all video memory, mapped or not.
- **Why:** scanout reads VRAM through the ContextDma and needs no BAR1; mapping everything up front used up the
  arena with the greeter's buffers. A static mapping survives a suspend.
- **Stock's likely reason (guess):** an up-front dumb-buffer map turns mmap failure into creation failure, which
  userspace handles better than a failing mmap.
- **Suspect it when:** an mmap of a DRM buffer fails with -ENOMEM (`kms_map_bar1: ... no BAR1 mapping`);
  arena use grows with buffers that were once CPU-mapped; a program gets SIGBUS on a mapped buffer after a resume.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_map_bar1`), `kernel-open/nvidia-drm/nvidia_rs_drm.c`
  (`nv_rs_kms_mem_bar1`, `nv_rs_gem_create_user_dumb`).
- **Status:** open; planned: unmap with the last CPU mapping.

### SD-1964b: block-linear KMS memory carries a kind hint
- **Stock:** `nvKmsKapiAllocateVideoMemory` (`nvkms-kapi.c:761-837`) sends no PTE kind; RM picks it from the attr bits.
- **nvdriver:** passes `caps.generic_page_kind` for block-linear allocations. That kind is not compressible, so a
  request for compression is not passed on either, and the reply says `compressible` 0 (#2772).
- **Why:** kept from before the request was aligned with stock; not re-derived.
- **Stock's likely reason:** guess: RM knows the chip's kinds and picks one that fits the attr bits, compression too.
- **Suspect it when:** block-linear or compressed surfaces show corruption or fail to allocate.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_alloc_memory`, `req_pte_kind`).
- **Status:** open, to be checked against REA.

### SD-2320 — Fixed 16 MiB BAR2 window on Turing with GSP-RM, instead of mappings on demand

- **Stock**: 620.85.02 `kbusMapBar2ApertureCached_VBAR2` (`kern_bus_vbar2.c:529`) maps memory into the CPU driver's part of BAR2 when it is needed, keeps a list of cached mappings and evicts the oldest. The driver uses the lower 16 MiB (`BUS_BAR2_RM_APERTURE_MB`). Its tables sit in the CPU-RM reserved memory, and it passes their root entry to GSP-RM in `UPDATE_BAR_PDE` (`kbusPatchBar2Pdb_GSPCLIENT`, `kern_bus.c:839-903`).
- **nvdriver**: With `gsp_bar2_window` 1, 2 or 3 (default 0) on Turing, maps the top 16 MiB of the kernel-side pool once, at BAR2 offset 0, with tables taken from that pool. It checks one page in both directions at boot and takes the entry back before GSP-RM stops (not if GSP-RM or the GPU is gone, an RPC timed out and none was answered since, or the command queue has fewer than two free pages). So that the unload request always finds room, an `ECC_NOTIFIER_WRITE_ACK` never takes the last free page of the command queue while the parameter is on; it stays owed and is dropped after eight failed tries, as with the parameter off. Stock's `_issueRpcAsync` takes any free page. With 1 the CPU mapping exists only during the check, with 2 also while page table writes are timed at boot. With 3 the CPU writes page tables through it, write-combined, until shutdown. New tables, also those of BAR1's on-demand part, come from the window while it has room. After that UVM tables come from system memory and all others from below the window (through BAR1, or PRAMIN without a BAR1 mapping). The tables of BAR1's on-demand part are freed only at teardown. When an update moves from one path to another, the driver first reads once through the old one. With the parameter off, BAR2 is not set up at all, as before.
- **Why**: UVM writes its page tables without the RM lock, so a window that moves would need new locking. The window is only for page tables.
- **Stock's likely reason**: Guess: stock maps many kinds of buffers through BAR2, more than fit in 16 MiB at once.
- **Suspect it when**: The log has a `BAR2 window: disabled` line, or a BAR2 MMU fault or a GSP-RM error appears only with the parameter on. With 3 also: GPU page faults on addresses that are mapped, or unified memory that gets slower once its page tables pass 16 MiB (`page tables made` in the log at unload; tables made at boot before the window opened are not counted).
- **Code**: `src/nvidia/src/mmu/gsp_bar2.rs` (comment `stock divergence SD-2320`), `src/nvidia/kernel/ga10x_bar2.rs`, `Ga10xMem::{pt_wc_off, alloc_pt, alloc_uvm_pt}` in `src/nvidia/kernel/ga10x_mem.rs`.
- **Status**: Open.

### SD-3860: a GA10x PF opted in through `sriov_bdfs` gets a 256 MiB BAR1

- **Stock:** 580.178.04 `nv_resize_pcie_bars()` never aims below the firmware's BAR1 size: it only grows BAR1 in the
  open module (`kernel-open/nvidia/nv-pci.c`) and does nothing in the proprietary one (`kernel/nvidia/nv-pci.c`).
- **nvdriver:** a verified GA10x PF named in `sriov_bdfs` has its BAR1 shrunk to 256 MiB when a VF BAR is unassigned
  and no VF is enabled. Every other SR-IOV PF keeps the firmware size.
- **Why:** the shrink frees bridge window space for the VF BARs of a capability that the reveal hooks expose.
- **Stock's likely reason:** not applicable (stock does not reveal SR-IOV on these boards).
- **Suspect it when:** BAR1 is 256 MiB on a GA10x board with `sriov_bdfs` set, or, on another SR-IOV PF, enabling VFs
  fails because the VF BARs are unassigned.
- **Code:** `kernel-open/nvidia/pci_adapter.c` (`nv_rs_pci_open`), comment `stock divergence SD-3860`.
- **Status:** open.

### SD-5410 — GK104 BAR1 bind uses posted `BAR1_BLOCK` readback and TLB invalidate instead of requiring `NV_PBUS_BIND_STATUS`

- **Stock:** 580.178.04 `_nv039290rm` (`KernelBus+4e8`, documented in `src/nvidia/src/mmu/bar1_setup.rs:34`) writes
  `0x1704 = 0x8000_0000 | block >> 12` and polls `0x1710` (`NV_PBUS_BIND_STATUS`) until bits `1:0` are clear,
  unless `GPU+917`, `GPU+918`, or `GPU+926` is set.
- **nvdriver:** After writing `0x1704` (`NV_PBUS_BAR1_BLOCK`), `run_kepler_bar1_selftest` performs a posted
  readback of `0x1704` (requiring equality with the written value on both bind and restore). When
  `0x1710` returns a PRI error word (`is_pri_error_word`, `0xbad0_011f` on GK104), the `0x1710` poll is skipped
  and synchronization relies on the subsequent `NV_PFB_PRI_MMU_INVALIDATE` (`NV_PFB_MMU_INVALIDATE_ALL`) and
  `MMU_CTRL_PRI_FIFO_EMPTY` wait; `None`, bus loss (`u32::MAX`), or a stalled/invalid poll when `0x1710` is
  mapped still fails (`bind_timed_out` / `restore_failed`).
- **Why:** `NV_PBUS_BIND_STATUS` (`0x1710`) was introduced in GM107 and is unmapped on GK104. Skipping only the
  PRI-error exception avoids failing every GK104 bind while still failing closed on bus loss or a stalled bind
  on chips that implement `0x1710`.
- **Stock's likely reason:** Guess: 580.178.04 targets Maxwell+ GPUs where `0x1710` is implemented; Kepler
  (dropped after R470) lacks that register.
- **Suspect it when:** A Kepler BAR1 self-test reports `bind_timed_out` or `restore_failed` with `None` or
  `u32::MAX` from `0x1710`, or BAR1 traffic observes stale instance-block state after a bind on a chip whose
  `0x1710` returns a PRI error word.
- **Code:** `src/nvidia/src/gpu/kepler_bar1.rs` (`run_kepler_bar1_selftest`, comment `stock divergence SD-5410`).
- **Status:** open.

### SD-5410b — Kepler BAR1 self-test omits `0x100cb8` (`NV_PFB_PRI_MMU_INVALIDATE_PDB`) on `ALL_PDB` invalidate

- **Stock:** 580.178.04 `legacy_hal::mmu_v1::encode_tlb_invalidate_mmio` writes `0x100cb8` even when
  `ALL_PDB` is set (as noted in `src/nvidia/src/mmu/kepler_tlb.rs:80,325`). By contrast, 470.256.02
  `_nv021829rm` (`0x417800`, documented in `src/nvidia/src/mmu/kepler_tlb.rs:38-42`) checks `t & 2` (`ALL_PDB`)
  and skips slot `+0x610` (`_nv022120rm`, `0x100cb8`) when `ALL_PDB` is set, matching Linux `nouveau`'s
  `gf100_vmm_invalidate`.
- **nvdriver:** `run_kepler_bar1_selftest` writes `NV_PFB_PRI_MMU_INVALIDATE` (`0x100cbc`) =
  `NV_PFB_MMU_INVALIDATE_ALL` (`0x8000_0003`, which sets `ALL_PDB`) without writing `0x100cb8`, matching
  `mmu::kepler_tlb::invalidate_trace` and 470.256.02.
- **Why:** Match Kepler's 470.256.02 GMMU invalidate sequence when flushing all PDBs rather than issuing an
  unneeded PDB register write from the 580 Maxwell helper.
- **Stock's likely reason:** Guess: the 580 Maxwell path shares a single invalidate helper that always emits
  the PDB write unconditionally, whereas 470's Kepler `_nv021829rm` guards it on `ALL_PDB`.
- **Suspect it when:** A Kepler TLB invalidation with `ALL_PDB` set appears to leave stale translations on a
  board that expects `0x100cb8` to be written first.
- **Code:** `src/nvidia/src/gpu/kepler_bar1.rs` (`run_kepler_bar1_selftest`, comment `stock divergence SD-5410b`).
- **Status:** open.

## UVM

### SD-5225: Non-GPL fallbacks for DMA-BUF export/import and UVM memcg/mm_ref/class_device/sysfs hooks

- **Stock:** OGKM 580.178.04 (`kernel-open/nvidia/nv-dmabuf.c`, `kernel-open/nvidia-uvm/`) builds with `MODULE_LICENSE("Dual MIT/GPL")` and links against `EXPORT_SYMBOL_GPL` `dma_buf_*`, `mmget_not_zero`/`__mmdrop`, `class_create`/`device_create`, `sysfs_create_link_nowarn`, and memcg fault charging helpers.
- **nvdriver:** Default non-GPL `KBUILD_MODNAME` builds gate those GPL-only hooks behind opt-in macros (`-DNV_RS_GPL_DMABUF=1`, `-DNV_RS_GPL_MM_REF=1`, `-DNV_RS_GPL_MEMCG=1`, `-DNV_RS_GPL_CLASS_DEVICE=1`, `-DNV_RS_GPL_SYSFS=1`) and fall back to non-GPL equivalents.
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so `dmabuf_p2p.o` and `uvm_node.o` import zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux exports DMA-BUF, `mm_struct` lifecycle, `class_create`/`device_create`, and memcg helpers as `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Suspect it when:** Cross-process UVM MM initialization, DMA-BUF P2P export, memcg fault accounting, or `/dev/nvidia-uvm` class-device creation behaves differently on a default non-GPL build.
- **Code:** `kernel-open/nvidia/dmabuf_p2p.c`, `kernel-open/nvidia/uvm_node.c` (`stock divergence SD-5225`).
- **Status:** open (opt-in via `-DNV_RS_GPL_DMABUF=1`, `-DNV_RS_GPL_MM_REF=1`, `-DNV_RS_GPL_MEMCG=1`, `-DNV_RS_GPL_CLASS_DEVICE=1`, `-DNV_RS_GPL_SYSFS=1`).

### SD-4354: `PageMask::next_coalesced_run` bridges unset pages across contiguous runs for CPU unmaps (helper-only)

- **Stock:** 580.178.04 `kernel-open/nvidia-uvm/uvm_va_block.h:1982-1993` (`for_each_va_block_subregion_in_mask`)
  iterates contiguous set subregions of a page mask, and `kernel-open/nvidia-uvm/uvm_va_block.c:6046-6055`
  unmaps CPU pages one contiguous subregion at a time without spanning unset gaps.
- **nvdriver:** `PageMask::next_coalesced_run(&self, from_page, may_bridge)` (helper-only; no production caller
  on `master` yet) merges consecutive set runs into one `BlockRegion` whenever every intervening unset page is
  present in `may_bridge` (for example, bits `{0, 2}` with bridge `{1}` yield `[0, 3)` instead of `[0, 1)` and
  `[2, 3)`). Callers must supply only live, CPU-unmapped pages in `may_bridge` so a coalesced
  `unmap_mapping_range` never crosses a closed hole or a kept CPU PTE.
- **Why:** alternating CPU-unmap patterns across a 2 MiB block otherwise incur one `unmap_mapping_range` call
  per contiguous run; coalescing across already-unmapped live gaps reduces VMA unmap overhead when the managed
  CPU unmap path is wired.
- **Stock's likely reason:** Guess: stock's common `for_each_va_block_subregion_in_mask` helper serves all
  per-subregion loops and unmap batching across unset gaps was not added separately.
- **Suspect it when:** a future caller passes an over-broad `may_bridge` mask into `next_coalesced_run`,
  causing an `unmap_mapping_range` to zap a kept CPU PTE or cross a closed VMA hole into an unrelated mapping.
- **Code:** `src/nvidia/src/uvm/managed.rs` (`PageMask::next_coalesced_run`, comment `stock divergence SD-4354`),
  `src/nvidia/src/uvm/managed_tests.rs` (`page_mask_next_coalesced_run_bridges_only_allowed_gaps`).
- **Status:** open (helper-only; no production caller on `master` yet).

### SD-90: a managed VMA split that Linux rolls back is undone in the range tables

- **Stock**: 580.178.04 `kernel-open/nvidia-uvm/uvm.c` [A]. `uvm_vm_open_managed` splits the VA range and points the
  ranges of the new VMA at its `vma_wrapper`. Linux 6.1 and 6.2 `__split_vma()` (`mm/mmap.c`) can fail after that:
  `vma_adjust()` returns `-ENOMEM` from `mas_preallocate()`, and `.close` runs on the new VMA with
  `vm_start == vm_end`. `uvm_destroy_vma_managed` then finds no range in the empty VMA and only frees the wrapper. The
  split stays, and the ranges of the new half still point at the freed wrapper. Linux 6.3 and later preallocates before
  `.open` and has no failure after it.
- **nvdriver**: `nv_rs_uvm_vma_close` takes an empty VMA as this rollback and calls `nv_rs_uvm_file_vma_unsplit` with
  the boundary that `.open` split. The upper ranges return to the original VMA, the two VA ranges become one unless
  their policies differ (a policy call before or after `.open`), and the two backing slots become one. If there is no
  memory for the joined backing pointer array, the two backing slots stay; every user of that table accepts them.
- **Why**: the VA range table has a fixed size here, stock's range tree does not. Left-over splits would fill it, and a
  later split of a valid mapping would then disable that mapping.
- **Stock's likely reason**: Guess: the rollback close was not considered; extra ranges under one VMA are normal for
  stock ("There can be multiple ranges under the vma already").
- **Suspect it when**: on Linux 6.1 or 6.2, after `mprotect` or `munmap` failed with `ENOMEM` on a managed mapping,
  that mapping loses a policy boundary, or its VA ranges differ from the ones stock reports.
- **Code**: `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_vma_close`), `src/nvidia/kernel/uvm_node.rs`
  (`nv_rs_uvm_file_vma_unsplit`, comment `stock divergence SD-90`), `src/nvidia/src/uvm/va_space.rs` (`join_managed`).
- **Status**: Open.

### SD-81: the managed ranges of a dying process stay until the file closes

- **Stock**: 580.178.04 `kernel-open/nvidia-uvm/uvm.c` [A]. `uvm_vm_close_managed` runs from `exit_mmap()` with
  `current->mm == NULL`. With `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` it makes the ranges zombies
  (`uvm_va_range_zombify`): they stay until `UVM_CLEAN_UP_ZOMBIE_RESOURCES` or the file close. Without that flag it stops
  all user channels of the VA space first and then destroys the ranges. `uvm_destroy_vma_semaphore_pool` only unmaps the
  pool from the CPU. 620.73.04 `uvm.c` [A]: when the VA space has an mm (`UVM_MM_INITIALIZE`), the mm file holds a user
  reference on it. `exit_mmap()` then runs from the `mmput()` in `uvm_release_mm`, after `uvm_va_space_mm_shutdown` has
  stopped and detached the channels, and the ranges are destroyed there as well.
- **nvdriver**: `nv_rs_uvm_vma_close` takes `mm_users == 0` as `exit_mmap()` (process exit, or the old mm of an
  `exec`) and never stops channels there. The managed ranges and their pages stay in both modes, split halves included.
  With an mm file (6xx profile, or a process that negotiated RM 610 or later) `exit_mmap()` runs after
  `VaSpace::mm_shutdown` has stopped the channels, as in stock, but the ranges still stay until the VA-space file closes.
  `nv_rs_uvm_file_release` stops the channels first and then frees each range once. Pages that a page tree with an
  unconfirmed channel stop maps (`TreeHold::Kept`) stay until that tree goes, at GPU removal or module unload. Pages
  whose TLB invalidate was not confirmed stay until a later one of the drain succeeds (`drain_deferred_tlb_and_frees`).
  `UVM_CLEAN_UP_ZOMBIE_RESOURCES` frees nothing. Semaphore pools are as in stock.
- **Why**: without an mm file (580 behaviour, or `UVM_MM_INITIALIZE` never called) the files of a killed process are
  still open in `exit_mmap()` and its channels may still run, so unmapping its managed pages there logged an Xid 31.
  Stopping channels needs the RM node lock, which is taken before `nv_rs_uvm_lock` and not under `mmap_lock`. With an mm
  file the channels are stopped by then, unless a stop was not confirmed; the same rule covers both cases.
- **Stock's likely reason**: the comment in `uvm_vm_close_managed` says the channels are stopped "to avoid spurious MMU
  faults in the system log". Guess: the ranges then go at once because nothing can use them any more.
- **Suspect it when**: a process shares its `/dev/nvidia-uvm` file and dies (or calls `exec` with the file still open),
  and its managed memory is not returned, or `mmap` at one of its addresses in another process fails with `EADDRINUSE`
  (only in a VA space without an mm; with one, stock refuses other processes too), until the last reference to the file
  is closed. Memory that stays longer than that points to an unconfirmed channel stop
  (`src/nvidia/src/uvm/channel_stop.rs`) or, also without one, to a TLB invalidate that keeps failing. If they no longer
  fail, the flush worker may have used up its retries before: the pages then stay until something else starts a drain,
  such as a UVM ioctl or the close of a UVM file. That the whole address space of a dead process stays while another
  process holds its mm file is stock behaviour, not this entry.
- **Code**: `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_vma_close`), `src/nvidia/src/uvm/va_space.rs`
  (`KernelFile::vma_closed_range`), both with the comment `stock divergence SD-81`.
- **Status**: Open.

### SD-76: a semaphore pool can be mapped for the CPU only once at a time

- **Stock**: 580.178.04 `kernel-open/nvidia-uvm/uvm.c:876-880` [A]. `uvm_mmap` over an existing semaphore pool calls
  `uvm_mem_map_cpu_user`, which returns `NV_OK` without mapping anything when the pool is already mapped
  (`uvm_mem.c:839`). The second `mmap` succeeds, but its pages are not there.
- **nvdriver**: the second `mmap` fails with `EADDRINUSE` while the first CPU mapping is active. A mapping that a split or
  move has disabled does not count, even while its VMAs still exist.
- **Why**: a pool records one CPU mapping. With two of them, on a `/dev/nvidia-uvm` file that two processes share, the
  close of one would clear the record and revoke the pages of the other.
- **Stock's likely reason**: guess: the early return serves internal callers; one process cannot map a pool twice, because
  the file offset has to equal the address.
- **Suspect it when**: a process that got the file from another one fails to `mmap` a semaphore pool with `EADDRINUSE`.
- **Code**: `src/nvidia/src/uvm/va_space.rs` (`mmap_va_space`, comment `stock divergence SD-76`).
- **Status**: Open.

### SD-77: UVM mappings are wiped in a forked child from the start

- **Stock**: 580.178.04 `kernel-open/nvidia-uvm/uvm.c` [A]. `uvm_mmap` sets `VM_MIXEDMAP | VM_DONTEXPAND | VM_DONTCOPY`
  (`:835`). `VM_WIPEONFORK` is added only in the `.open` callbacks (`:607`, `:697`). A child that inherits the mapping
  after `madvise(MADV_DOFORK)` has it disabled there, which also unmaps the parent's pages; the parent maps them again.
- **nvdriver**: `nv_rs_uvm_mmap` sets `VM_WIPEONFORK` as well. The kernel then copies no page table entries to the child,
  and the parent's stay in place. The exception is a program that clears the flag with `madvise(MADV_KEEPONFORK)`, and
  `VM_DONTCOPY` with `MADV_DOFORK`, on a kernel before 6.9, which copies the entries before it calls `.open`: they are
  removed from both, as in stock, and the driver maps the parent's pages again at once. If that fails, the parent's
  mapping is disabled. For managed memory its range is closed as well; a semaphore pool stays and can be mapped again.
- **Why**: managed memory here is populated when it is mapped, not by CPU faults, so entries that a fork removes from the
  parent do not come back by themselves.
- **Stock's likely reason**: guess: its CPU fault handler maps the parent's pages again on the next access, so it does
  not need the flag from the start.
- **Suspect it when**: `/proc/<pid>/smaps` shows the flag `wf` on a UVM mapping, `madvise` on it behaves differently
  from stock, or, before 6.9, a parent gets `SIGBUS` on managed memory after a fork with both flags cleared.
- **Code**: `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_mmap`, comment `stock divergence SD-77`;
  `nv_rs_uvm_disable_forked_vma`).
- **Status**: Open.

### SD-78: writable CPU entries of UVM memory are created dirty

- **Stock**: 580.178.04 `kernel-open/nvidia-uvm/uvm_va_block.c` (`uvm_cpu_insert_page`) [A] inserts with plain
  `vm_get_page_prot()`. The CPU sets the dirty bit at the first write to each page.
- **nvdriver**: on x86, `nv_rs_uvm_page_prot` adds `_PAGE_DIRTY` to a writable protection. #1554 introduced it.
- **Why**: it saves the hardware update of the dirty bit at the first write to each page.
- **Stock's likely reason**: guess: stock enters its fault handler for the first access anyway, so the bit costs little.
- **Suspect it when**: `/proc/<pid>/smaps` counts UVM pages as dirty that were never written, or `pfn_pte()` warns about a
  dirty entry without write permission.
- **Code**: `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_page_prot`, comment `stock divergence SD-78`).
- **Status**: Open.

### SD-92: an unmap that cannot be completed on the GPU refuses the file's UVM calls, except teardown

- **Stock**: a TLB invalidate is a push, and whoever depends on it waits for its tracker without a limit
  (`uvm_tracker_wait`, 580.178.04 `uvm_tracker.c:331`). The wait ends early only on a global fatal error
  (`uvm_tracker_check_errors`, `uvm_tracker.c:388`); a channel error becomes one (`uvm_channel_check_errors`,
  `uvm_channel.c`; `uvm_global_set_fatal_error`, `uvm_global.h`). From then on every command of every process gets that
  status in `rmStatus` before its handler runs, also `UVM_FREE` and the unregister commands (`UVM_ROUTE_CMD_*`,
  `uvm_api.h:45-107`), `uvm_open` and `uvm_mmap` fail with its errno (`uvm.c`), and only `UVM_DEINITIALIZE`, munmap and
  the file close go on. It is never cleared without the builtin tests.
- **nvdriver**: an invalidate that fails after an munmap or an eager managed mapping stays owed by the file, and so
  does the removal of an unmapped managed range's PTEs when it fails (no memory for a split, a table write). The file's
  next UVM command tries both again, with the RM node lock if needed. If something is still owed then, `rmStatus` is
  `NV_ERR_TIMEOUT` (0x65) and the handler does not run. The system call returns 0.
  - Only the file that owes something is refused, and `UVM_MM_INITIALIZE` when its target file does.
  - Teardown (`ioctl::is_teardown`) runs: `UVM_FREE`, `UVM_UNMAP_EXTERNAL`, `UVM_UNREGISTER_CHANNEL`,
    `UVM_UNREGISTER_GPU_VASPACE`, `UVM_UNREGISTER_GPU`, `UVM_DISABLE_PEER_ACCESS`, `UVM_DESTROY_RANGE_GROUP`,
    `UVM_CLEAN_UP_ZOMBIE_RESOURCES`.
  - The refusal ends when every removal and invalidate the file owes is done, on all its GPUs, or the program has
    unregistered the GPU VA spaces that owe them. If the channels of such a space have stopped, nothing uses its stale
    translations. Its removal may still be retried then, and so may the PTE removals and the invalidate it owes; the
    pages wait until those are done or the space is gone. If a channel stop was not confirmed, the channel may still
    use them: the page tree is kept whole and counts as held (next point).
  - A range that waits only for a held page tree (a channel or the page directory's removal was not confirmed), or for
    one whose tables went with the GPU's video memory (after a system sleep, SD-48), refuses nothing: no retry can help.
    If another tree of the file still owes the range a PTE removal or an invalidate, that refuses as above.
  - Such a range keeps its pages until the hold ends or the tree is gone. The hold can end first: when a GPU VA space
    whose channels have stopped is unregistered and RM does not confirm the removal of its page directory
    (`TreeHold::PendingUnset`), the drain removes the PTEs from that tree while the removal is retried, and frees the
    pages once no other tree holds the range. A tree that lost its tables has to go first.
  - `UVM_DEINITIALIZE` returns success before any of this, as in stock. `NV_RS_UVM_EXPORT_DMABUF`, nvdriver's own
    command, has its own handler and is not refused: it changes no mapping, and RM checks the caller's right to the
    memory.
  - mmap is not refused: it runs under `mmap_lock`, where a busy RM node lock is normal and leaves an invalidate owed.
- **nvdriver, a broken UVM kernel channel**: a push that times out ends the channel, and with it the GPU's replayable
  fault service, until the GPU's next boot (SD-172). It is what a channel error is in stock, so every file with a GPU VA
  space on that GPU gets `NV_ERR_RC_ERROR` (0x60) from then on for every command except teardown (the list above) and
  `UVM_DEINITIALIZE`, its mappings of the UVM node fail with `-EIO`, and no GPU VA space is registered on the GPU
  (`LOST_SERVICE_REFUSAL`). A program whose GPU waits on a fault thus learns it from its next UVM command, whichever
  call broke the channel, instead of from an accepted request whose pages nobody moves. Only that GPU's users are
  refused, where stock refuses every process: the other GPUs' channels and fault services go on, and the GPU gets its
  own back at its next boot, where stock needs the module reloaded. Teardown goes on for that reason: a boot needs the
  GPU's users gone. A file that has unregistered its GPU VA space there is refused nothing, even while the page tree is
  kept because a channel's stop was not confirmed. `NV_RS_UVM_EXPORT_DMABUF` is not refused here either: it needs no
  fault service, and RM checks the caller's right to the memory. Only a GPU that serviced pageable faults counts (`uvm_r620_faults=3`); one without that service, or
  whose service ended with the GPU, refuses nothing.
- **Why**: a failed invalidate here is a timeout of one GPU and is retried, so it need not end UVM for every program. As
  it is not final, the program must be able to clean up. The status is the one of an invalidate that timed out and not
  `BUSY_RETRY`, although the same call can succeed later: libcuda repeats `UVM_REGISTER_GPU_VASPACE` and
  `UVM_MM_INITIALIZE` at once and without a limit while it gets `BUSY_RETRY` (580.178.04 `0x44a2f9`, `0x449ead`;
  620.85.02 `0x4e76b9`, `0x4e726d`), so `cuCtxCreate` on a healthy GPU would never return.
- **Stock's likely reason**: "the driver should refuse to do anything other than try and clean up as much as possible"
  (comment at `uvm_global_set_fatal_error`).
- **Suspect it when**: UVM commands of one program keep returning `NV_ERR_TIMEOUT` while others work, or a program runs
  on after a UVM error that would have stopped every program with stock.
- **Code**: `src/nvidia/kernel/uvm_node.rs` (`nv_rs_uvm_file_ioctl`, `nv_rs_uvm_file_mmap`, `owner_lost_service`),
  `src/nvidia/kernel/uvm_r620.rs` (`service_lost`), `src/nvidia/src/uvm/ioctl.rs` (`is_teardown`).
- **Status**: open.

### SD-84: an external sysmem mapping is looked up as a whole or in batches of up to 32 MiB, not per PTE buffer

- **Stock**: 580.178.04 `uvm_map_external.c`. `uvm_pte_buffer_get` (`:133-210`) queries as many PTEs from RM as fit in
  its buffer (`MAX_PTE_BUFFER_SIZE`, 96 KiB) or as the mapping still needs, in one call: 12,288 4 KiB PTEs (48 MiB)
  or 6,144 2 MiB PTEs of 16 bytes (12 GiB). `map_rm_pt_range` (`:280-352`) writes the queried PTEs chunk by chunk
  (`copy_ptes`) and queries again only when the next chunk is not fully in the buffer. So a mapping up to one buffer
  is queried whole before its first PTE is written, a failed query writes none of its PTEs, and a failed write is
  followed by no further query.
- **nvdriver**: `map_external_sysmem_runs_with` first asks whether one DMA segment holds the whole range. If so, that is
  the only lookup, before the first PTE write and for any length. Otherwise `map_external_sysmem_runs_source` looks up
  one 2 MiB window per call. In both cases a window that takes a 2 MiB PTE is staged, and the staged run is written when
  it holds 16 windows (32 MiB), when a window does not continue it, or at the end. With one lookup per window, a full
  batch is written before the next lookup. The differences on failure:
  - One segment: a failed lookup writes nothing (after `NO_MEMORY` the mapping goes on with one lookup per window). For a
    mapping larger than stock's buffer, stock has written the PTEs of the queries before the failed one. When a write
    fails, the whole range has already been looked up.
  - One lookup per window: up to 15 windows after a window whose write fails have already been looked up. Stock looks
    further ahead inside one buffer, but never past its end.
  - One lookup per window: a failed lookup first writes the windows staged before it. A failure of that write
    (`NO_MEMORY`) is returned instead of the lookup's status.
  - Pages that were looked up may stay DMA-mapped until the allocation is freed. The caller unmaps the written prefix
    from the GPU in every case, with the windows of a failed batch whose PTE may be in place.
- **Why**: Each batch is one BAR1 write-combining run and one `sfence`. A 2 MiB window has one PTE, so writing each
  window before the next lookup leaves nothing to batch: 512 writes per GiB instead of 32. The DMA scratch buffer
  holds one window, so a 96 KiB query as in stock does not fit it. Writing the staged windows on a failed lookup
  reports the first failure in VA order, as with one write per window.
- **Stock's likely reason**: The comment at `MAX_PTE_BUFFER_SIZE` says it: large enough to amortize the call into RM,
  small enough for the CPU caches.
- **Suspect it when**: A failed `UVM_MAP_EXTERNAL_ALLOCATION` of system memory returns another status than stock or
  leaves DMA mappings of pages after the failed window.
- **Code**: `src/nvidia/kernel/uvm_node.rs` (`map_external_sysmem_runs_with`, `map_external_sysmem_runs_source`,
  comment `stock divergence SD-84`; `Pde0Batch2m`).
- **Status**: Open.

### SD-176: an empty UVM page table stays attached until a 2 MiB mapping needs its place

- **Stock**: 580.178.04 `uvm_page_tree_put_ptes_async` (`uvm_mmu.c:1231-1360`; 620.73.04 `:1246-1375`) [A]. When the
  last entry of a page table is released, it clears the PDE, invalidates the TLB and frees the table.
- **nvdriver**: an unmap clears the entries and leaves the empty 4 KiB or 64 KiB table attached. An external mapping
  that can use a 2 MiB PTE for a window first detaches the tables left there (`detach_tables_under_2m`), with one TLB
  invalidate for the whole mapping, and the tree uses them again for its next page tables. Their memory goes when the
  GPU VA space does. Not detached: tables under managed memory, under system memory that is not one DMA segment, and
  under peer memory mapped through BAR1. Those windows keep 4 KiB or 64 KiB PTEs. The first external mapping over a
  table that pageable memory (HMM) used does not detach it either: the HMM callback clears entries without the tree's
  lock, so the tree still counts them as set (`PtPage::small_nonzero`) until that external mapping has been unmapped.
- **Why**: a replacement counts on the table of a window it unmaps (`prepare_replace_small_tables`), so that it cannot
  run out of memory after the old mapping is gone. An address that is mapped again with the same page size needs no
  new table and no PDE write.
- **Stock's likely reason**: guess: it frees the table's memory at once, and the next mapping may use any page size.
- **Suspect it when**: a mapping at an address that was used before is slow to make or to access, or the page tables
  of a long-running process take more memory than on stock.
- **Code**: `src/nvidia/kernel/uvm_node.rs` (`detach_tables_under_2m`, comment `stock divergence SD-176`).
- **Status**: Open.

### SD-114: an evicted device page that a GPU may still translate, or whose copy fails, is not replaced
- **Stock:** at a VA space's end and at GPU removal, `uvm_hmm_unregister_gpu` (`uvm_hmm.c:322-375`,
  open-gpu-kernel-modules 615.71.09) migrates every device page of the GPU back to system memory and retries until each
  one has moved (`uvm_hmm_pmm_gpu_evict_pfn`, `uvm_hmm.c:235-275` in 580.178.04: `migrate_device_range`, the copy, and a
  zeroed page installed if the copy fails, "This could result in data loss in the application"). Its GPU mappings are
  always torn down first, so every page moves in the end.
- **nvidia_rs:** the same eviction runs at the VA space's end (`nv_rs_uvm_hmm_evict`) and at GA10x end, at removal and
  before a suspend's teardown, while the GPU can still copy (`nv_rs_uvm_hmm_gpu_evict`). Only a copied page is
  installed: a page whose copy fails keeps its data in video memory and is tried again (after a copy the channel
  refused, with no ready channel, the eviction pass copies no further page and the next pass tries them again; a copy
  that failed on its own leaves only its page, and the pass goes on), and a page of a GPU that went is not evicted. A
  CPU access to such a page then fails with SIGBUS (`nv_rs_hmm_devmem_migrate_to_ram`), so no zeroed page ever stands in
  for data that a prefetch or migration had moved to the GPU. Two further differences remain. A device page whose
  address some block still has a PTE, a held page or a stale page at (a GPU PTE clear or TLB invalidate that was not
  confirmed) is skipped, and the others are retried up to `NV_RS_UVM_HMM_EVICT_TRIES` times rather than without end. A
  page left at the VA space's end stays in video memory, unlinked, until a CPU access migrates it back; when its GPU
  goes it is not evicted (no block holds it), and its data is lost. A page left when its GPU goes stays device-private
  on a retired range (`nv_rs_hmm_devmem_dead`), and its next CPU access fails with SIGBUS. The video memory roots under
  such pages stay reserved in the RM allocator while the GPU's stop is not confirmed (its DMA quarantined after
  `ga10x::end`), so no later allocation is placed where the GPU may still write; once it is confirmed they go back with
  the next release of empty roots. Every device page pins the module while it exists (`rmmod` reports it in use), so a
  page an eviction left or such a copy still reads never reaches unloaded code; a CPU access to a page such a copy still
  reads fails with SIGBUS until the stop is confirmed, rather than faulting again.
- **Why:** moving such a page makes the kernel invalidate its CPU mapping, and that invalidation waits until the GPU's
  TLB invalidate is confirmed or its DMA is confirmed stopped (`nv_rs_uvm_hmm_invalidate`). The eviction holds
  `nv_rs_uvm_lock`, and at GPU removal the RM API node lock, which that confirmation (`nv_rs_uvm_hmm_gpu_quiesced`)
  needs. Stock has no such page: it unmaps under its own locks and never keeps a translation it could not retire.
- **Stock's likely reason:** Guess: the data of a device page exists only in that GPU's memory, and a zeroed page lets
  the device-private pages go so that the GPU can be unregistered. Here a page left on a retired range holds its video
  memory root until its mapping goes, which the retired range already allows; an explicit fault is chosen over zeros
  that a process would read as its data.
- **Suspect it when:** after a GPU fault, a copy failure or a TLB invalidate failure with HMM migration on
  (`uvm_hmm_migration=1`), a process gets SIGBUS on memory it had prefetched or migrated to a GPU, or the log has
  "device pages could not go back to system memory" or "goes with ... device pages not moved back". The first is logged
  at a VA space's end (`nv_rs_uvm_hmm_evict`), the second at a GPU's removal and before a suspend's teardown
  (`nv_rs_uvm_hmm_gpu_evict`). Neither is an exact count of failed copies: it counts the pages the last pass took and
  did not move, including those it did not try once the channel refused a copy, and is 1 with no page scanned when the
  pass could not allocate its arrays; and it leaves out a page whose address is busy (an unconfirmed GPU PTE clear or
  TLB invalidate, which logs its own mapping error without a page count) and, at a GPU's removal, a page no block holds
  any more (its VA space ended without it), so the log can stay silent about them. There is no check before a suspend or
  a removal: the eviction runs inside the teardown, which goes on whatever it leaves. A page left at a VA space's end
  goes back to system memory when a CPU access copies it while its GPU is there; once its GPU is removed it is not
  evicted, its next CPU access fails with SIGBUS, and its data is lost. A page left at a GPU's removal fails the same
  way and keeps its video memory root and module reference until the process unmaps it or exits; a new boot of the GPU
  brings its fault service back, not those pages.
- **Code:** `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_hmm_evict`, `nv_rs_uvm_hmm_gpu_evict`,
  `nv_rs_uvm_hmm_page_busy`, `NV_RS_UVM_HMM_EVICT_TRIES`, comment `stock divergence SD-114`);
  `kernel-open/nvidia/hmm_adapter.c` (`nv_rs_hmm_devmem_migrate_to_ram`, `nv_rs_hmm_devmem_evict_page`,
  `nv_rs_hmm_devmem_evict`); test `tests/kernel-module-gate/test_hmm_adapter_copy_failure.py`;
  `src/nvidia/kernel/rmapi_node.rs` (`nv_rs_rmapi_gpu_remove`, `HMM_VRAM_CLIENT`).
- **Status:** open.

### SD-269: a GPU that stops confirming TLB invalidates during its end keeps HMM pages it may still write

- **Stock:** UVM retains the GPU from RM while a VA space uses it, so the GPU never goes before
  `uvm_hmm_unregister_gpu` (`uvm_hmm.c:322-375`, open-gpu-kernel-modules 615.71.09) unmapped it from every block,
  with the GPU still running. A CPU invalidation waits for its unmap push without a limit (`uvm_tracker_wait`), ended
  early only by a global fatal error (SD-92).
- **nvidia_rs:** a GA10x GPU can end while VA spaces still use it (removal, a suspend's teardown). From before its slot
  leaves `ACTIVE` until `nv_rs_uvm_vid_area_ending` returns, HMM can still reach it for TLB invalidates
  (`ga10x::hmm_end_begins`, `nv_rs_uvm_hmm_gpu_flushable`). The fault service is closed first, so HMM maps nothing on it
  again, then every HMM PTE of the GPU is cleared, a kept tree's and a closed file's block's too, and one TLB invalidate
  confirmed for all of them (`nv_rs_uvm_hmm_gpu_unmap`), before its device pages move back. From then until its DMA stop
  is confirmed the GPU holds no translation to a pageable page. A CPU invalidation in that time goes on trying while the
  GPU is reachable. What differs: an invalidate the GPU does not confirm while still reachable is tried again, 1 ms
  apart, for about one second in all, each try's own wait for the GPU included, the last one possibly ending after it
  (`NV_RS_UVM_HMM_END_MS`), by the end's unmap, which holds the RM API node lock and `nv_rs_uvm_lock` meanwhile, and by
  each callback. Then the callback returns, and the pages stay referenced and DMA-mapped (held) until the GPU's DMA stop
  is confirmed, or for good. Such a GPU, and one whose hardware is gone, may still write through a translation it
  cached: into a page the CPU write-protected, or after `fork()` into the copy-on-write page the other process keeps.
  The log has "GPU ... ends with mappings whose TLB invalidate was not confirmed" or "HMM invalidate: GPU ... is
  ending".
- **Why:** the end waits for `nv_rs_uvm_lock` in `nv_rs_uvm_hmm_gpu_unmap`, and a task holding that lock can reclaim
  into the callback; a callback that waited for the end without a limit could wait for itself. A GPU that answers
  confirms the first invalidate.
- **Stock's likely reason:** its GPU outlives every mapping of it, and its fatal error stops all UVM work.
- **Suspect it when:** a process sees data it did not write after `fork()` or `mprotect()` while a GPU was being
  removed or suspended, together with one of the log lines above.
- **Code:** `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_hmm_gpu_unmap`, `nv_rs_uvm_hmm_invalidate`,
  `NV_RS_UVM_HMM_END_MS`, comment `stock divergence SD-269`); `src/nvidia/kernel/ga10x.rs` (`hmm_end_begins`,
  `vid_area_ending`, `get_hmm`); `src/nvidia/kernel/uvm_node.rs` (`nv_rs_uvm_hmm_gpu_flushable`).
- **Status:** open.

### SD-172: `UVM_MIGRATE` over pageable memory runs after the ioctl's locks, a page at a time
- **Stock:** `uvm_api_migrate` (`uvm_migrate.c:839-1066`, open-gpu-kernel-modules 615.71.09) holds the VA space's
  mm (`mmap_lock`) and the VA space lock for the whole call. A range that no VA range covers is
  `UVM_API_RANGE_TYPE_CDMM` (`uvm_policy.c:60-104`) and goes through `uvm_hmm_migrate_ranges` (`uvm_hmm.c:3464-3510`):
  to the CPU, or to the GPU when pageable migrations are on, where the pages are moved into video memory
  (`uvm_hmm_va_block_migrate_locked`, `uvm_hmm.c:3319-3462`). A page is made CPU-resident through `hmm_range_fault`,
  which fails any fault with `-EFAULT`. The semaphore of an asynchronous call is released before the VA space lock is
  dropped.
- **nvdriver:** the checks under the RM API node lock and `nv_rs_uvm_lock` are stock's; the rest runs after both are
  dropped, with the mm retained (`nv_rs_uvm_hmm_migrate_api`). Three differences:
  1. With `uvm_hmm_migration=1` and a GPU destination (HMM H4f-2), the VMAs of the whole span are checked first, as
     the CPU side does (`nv_rs_hmm_vma_eligible_range`: a PROT_NONE, userfaultfd-armed or `/dev/nvidia-uvm` VMA gives
     `NV_ERR_INVALID_ADDRESS`); then each 4 KiB page moves on its own (`nv_rs_uvm_hmm_migrate_gpu_page`), where stock
     moves up to a 2 MiB block per `migrate_vma_setup`. Each page's device page is pre-allocated, then the
     `mmap_lock` taken again, the VMA checked again, and the page migrated and mapped on the destination GPU as a GPU
     fault's (HMM H4c, `nv_rs_uvm_hmm_migrate`), read-write and atomic when the VMA is writable, else read-only (stock
     maps the destination `UVM_PROT_READ_WRITE_ATOMIC` for an unmapped page, `uvm_migrate.c:93-100`). A page that
     does not move is made resident on the CPU (`nv_rs_hmm_make_resident_cpu` for that page), as stock's
     `hmm_make_resident_cpu` fallbacks (`uvm_hmm.c:3343-3351`, `:3401-3411`), but without a GPU mapping: the GPU maps
     it at its first fault there. A page in another GPU's memory is not moved directly but comes back to the CPU this
     way too, and that copy runs on the channel of the GPU that holds it, as for a CPU access to the page: if it
     times out, that GPU loses its pageable fault service (below), also when the destination's channel is healthy.
     A page that moved but whose GPU PTE could not be written (its table missing) ends
     the call with `NV_ERR_NO_MEMORY`, the page in video memory, as stock's `block_migrate_add_mappings` failure
     (`uvm_migrate.c:152-197`); one whose PTE was written but whose TLB invalidate was not confirmed ends it with
     `NV_ERR_RC_ERROR`, as stock's when its mapping's push fails, the PTE retired once an invalidate is confirmed, as
     a fault's; so does one held by an earlier invalidation whose TLB invalidate was not confirmed, the page in video
     memory unmapped; so does one that moved after its tree or the GPU's pageable fault service went under the
     call's locks, without a PTE. One whose block an invalidation entered meanwhile moves unmapped and counts as
     migrated, as stock's invalidation unmaps it once the migration releases the block lock. A page whose copy fails
     ends the call
     with `NV_ERR_RC_ERROR`, or `NV_ERR_TIMEOUT` when it timed out, the page in system memory and the semaphore of an
     asynchronous call not released; a timeout also withdraws the GPU's pageable fault service (its channel takes no
     further push until the GPU's next boot builds it again and publishes its fault buffer).
     The channel is the GPU's one UVM kernel channel, which its replayable fault service pushes on too, so a
     prefetch's timed-out copy ends that GPU's pageable fault service for every VA space, and nothing restores it
     before that boot. Stock has no push timeout: it waits for the push as long as it takes, a warning printed each
     time `uvm_spin_loop` returns `NV_ERR_TIMEOUT_RETRY` (`wait_for_entry_with_spin`, `uvm_tracker.c:301-322`;
     `uvm_common.c:249-279`), and a channel error there is global: `uvm_channel_check_errors`
     (`uvm_channel.c:2091-2125`) sets the fatal error of the whole module (`uvm_global_set_fatal_error_impl`,
     `uvm_global.c:420-438`), which every later wait reports and every open and mmap of `/dev/nvidia-uvm` refuses
     (`uvm.c:143-149`, `:758-767`) until the module is reloaded (its reset, `uvm_global_reset_fatal_error`, is
     called only by `uvm_channel_test.c`). nvidia_rs narrows that to the one GPU's pageable fault service, with the
     GPU's next boot as its recovery; stock has no separate channel for prefetch copies either, and none is added
     here. Every VA space on that GPU is told: its UVM calls fail with `NV_ERR_RC_ERROR` from then on (SD-92).
     That boot restores the service, not the data: the copy back of every VA space's device pages on that GPU
     needs the same channel, so a CPU access to one fails with SIGBUS from the timeout on, the eviction before the
     GPU's teardown cannot move them, and restarting the GPU discards every process's data migrated to it (SD-114).
     Stock loses that data too, on every GPU (lines of the 580.178.04 sources): its own prefetch copies on the same
     channel pool (`uvm_hmm_migrate_ranges`, `uvm_hmm.c:3446`), and once a channel error has set the module's fatal
     error every CPU fault on a device page fails before any copy is tried (`devmem_fault_entry`, the `migrate_to_ram`
     of `uvm_pmm_gpu.c:3204`/`:3219`, reaches `uvm_va_space_cpu_fault`, which returns `VM_FAULT_SIGBUS` for
     `uvm_global_get_status() != NV_OK`, `uvm_va_space.c:2537-2543`, `:2729-2738`), while the eviction at GPU
     unregistration fills a page whose copy back fails with zeros (`uvm_hmm_pmm_gpu_evict_pfn`, `uvm_hmm.c:257-262`); a
     copy that never completes leaves stock's CPU faults on those pages waiting on the channel without end. Neither has
     a way back to the data, and stock recovers no channel, so none is added here.
     Another call that finds
     the service withdrawn so, before its next page or under the locks before a copy (`HMM_TARGET_WITHDRAWN` from
     `nv_rs_uvm_hmm_migrated_check`: the fault buffer still published, the channel not ready), ends with
     `NV_ERR_RC_ERROR` as well and does not release its semaphore: its pages not reached have no fault service left
     to move them, so the call does not report them as accepted. That holds wherever the withdrawal is seen: a call
     whose destination GPU's service was withdrawn before the ioctl took its target still gets that GPU as its target
     (`hmm_migrate_tree` tells a withdrawn service from a missing target, which reports `NV_OK`; it does so whatever
     the tree's state, a quarantined one or one that refuses new maps included) and fails at its first
     check; when that withdrawal took the system's last pageable fault service, and with it the VA space's pageable
     access, the ioctl itself returns `NV_ERR_RC_ERROR` for a destination on that GPU
     (`Backend::pageable_service_withdrawn`, only while the module configuration allows HMM:
     `Environment::pageable_configured`), where any other refusal of pageable access, `uvm_disable_hmm=1` included,
     stays `NV_ERR_INVALID_ADDRESS`;
     and a withdrawal after the last page's check is caught by one more check under the lock the semaphore release runs
     under, also when the last page was made resident on the CPU at its last try. That check is ordered against the
     withdrawals made under `nv_rs_uvm_lock` (another pageable `UVM_MIGRATE`'s copy); a CPU fault's copy back of a
     device page (`migrate_to_ram`, under the RM API node lock) can still withdraw the service between it and the
     release, so a released semaphore means the request was accepted, not that a fault service is still there for the
     pages it left behind. The CPU fallback covers more pages
     than stock's:
     - a page that `uvm_hmm_must_use_sysmem` keeps in system memory (not anonymous, for example a readable
       file-backed mapping; COW-shared after `fork()`; `VM_IO`, `VM_PFNMAP`, `VM_MIXEDMAP`, hugetlb or DAX), as
       stock's;
     - a system page the destination GPU maps already (H3), and a page another GPU's or file's mapping of which could
       not be confirmed gone: stock unmaps them and moves the page;
     - a page whose migration found the RM API node lock or `nv_rs_uvm_lock` busy 100 times, each after the
       `mmap_lock` went and 1 ms passed: stock waits for its locks. The HMM block mutex
       (`nv_rs_uvm_hmm_block_mutex`) is not tried: the ioctl waits for it, as stock for its block lock.
     Other pages stay where they are, nothing populated, each moving at its first GPU fault (the H4f-1 behaviour):
     - a page without a device page for it (no device memory set up for the GPU, none free, or the RM API lock busy
       for a new 2 MiB root on the last try): stock's `uvm_va_block_populate_pages_gpu` fails the call instead; a
       page on the destination GPU already stays there;
     - the pages not reached once the GPU VA space's page tree went since the ioctl's checks, was unregistered (a tree
       whose teardown invalidate failed stays until a later one succeeds, and takes no new mapping), was quarantined
       (its directory unbound by RM, say: it refuses maps until a rebind, as for a fault), or was replaced by a new
       registration (a tree of another creation generation, even at the same root address), or once the GPU
       stopped servicing pageable faults otherwise than by a broken channel (its fault buffer unpublished, the GPU
       gone; `nv_rs_uvm_hmm_migrated_check`, before each page and again under the locks
       before it is copied): the call stops there with `NV_OK`, the pages before it moved, none after it made resident
       on the CPU; stock's VA space lock keeps the GPU VA space for the whole call;
     - the pages not reached once the entry gate is closing for system sleep (SD-39): the call stops with `NV_OK`
       rather than hold the closer past its 12 s. A fatal signal ends it with `NV_ERR_BUSY_RETRY`, and the VA space's
       mm file closing with `NV_ERR_INVALID_ADDRESS`; stock checks neither, and moves up to 2 MiB per step.
     A VA space initialized before any GPU serviced pageable faults has no MMU notifier from `UVM_INITIALIZE`: the
     ioctl registers it before the `mmap_lock`, as the fault worker does (`nv_rs_uvm_mm_notifier_ensure`, one caller
     at a time per VA space, the others taking its outcome); if that fails, the VA space stops advertising pageable
     access and the call fails with `NV_ERR_NO_MEMORY`, its semaphore not released: its pages would have no fault
     service left to move them. A registration a pending signal
     interrupted (`-EINTR`) refuses nothing: the call fails with `NV_ERR_BUSY_RETRY`, and the next call or GPU fault
     registers again. Another call of the same VA space already past its checks fails the same way
     (`NV_ERR_NO_MEMORY`, no release) when the refusal comes before its final check. Stock registers in
     `UVM_INITIALIZE` and fails that ioctl instead.
     The semaphore of an asynchronous call is released after the last page, as stock's after its migration. With
     migration off, or for a VA space initialized with `UVM_INIT_FLAGS_DISABLE_PAGEABLE_MIGRATIONS`, the destination
     is the CPU, as stock's with `pageable.migrations_enabled` false (`uvm_migrate.c:984-987`, `:992-995`); such a VA
     space's GPU faults also leave its pages in system memory (`uvm_hmm_must_use_sysmem`). That is stock's default:
     `uvm_disable_sam_migration` is true (`uvm_va_space.c:50`, 615.71.09 to 621.73.03), and `uvm_hmm_migration` is
     off by default. Observed on the 615.71.09 stock driver (`nvdiag` 26 and 27, `/proc/self/pagemap` after each
     step): by default 16 MiB of `mmap()` memory stays in system memory after GPU writes, a prefetch to the GPU and a
     prefetch of untouched memory to the GPU (all 4096 pages); with `uvm_disable_sam_migration=0` all 4096 pages are
     device-private after each of them, and in system memory again after a prefetch to the CPU. No `AccessedBy` GPU is
     mapped after the migration (`uvm_va_block_add_mappings_after_migration`): nvidia_rs keeps no HMM policy.
  2. The CPU side populates each VMA as `uvm_populate_pageable_vma` does (`handle_mm_fault`, then
     `get_user_pages_remote`), so a failed page gives that function's status (for example `NV_ERR_NO_MEMORY`) where
     stock's `hmm_range_fault` gives `NV_ERR_INVALID_ADDRESS`.
  3. Between the checks and the work, and between one page and the next, no UVM lock is held. A semaphore pool freed meanwhile makes the release fail
     with `NV_ERR_INVALID_ADDRESS`, also when the file has allocated another pool at the same address since: the
     release writes only to the pool allocation the checks found (`nv_rs_uvm_file_semaphore_serial`). A VA range
     created over the span meanwhile no longer stops the population (a VMA of `/dev/nvidia-uvm` does: it fails with
     `NV_ERR_INVALID_ADDRESS`). A VMA unmapped between pages ends the call with that page's status
     (`NV_ERR_INVALID_ADDRESS`), the pages before it moved.
- **Why:** the RM API node lock and `nv_rs_uvm_lock` are taken under the `mmap_lock` elsewhere (`mmap`, `munmap`'s
  `.close`), and a device page's `migrate_to_ram` needs the RM API node lock; the population has to run without them,
  and the migration only tries them under the `mmap_lock`, as the fault worker's does. The H4c migration it reuses
  moves one page per call and pre-allocates its device page without the `mmap_lock`.
- **Stock's likely reason:** its VA space lock is a rwsem below the `mmap_lock` (`uvm_va_space_mm.h`'s lock order).
- **Suspect it when:** `cudaMemPrefetchAsync` of `malloc()` memory to a GPU is slow (a page at a time) or leaves
  pages in system memory under contention with `uvm_hmm_migration=1`, or a waiter on its semaphore expects pages on
  the GPU that stayed in system memory (success, or a released semaphore, does not prove GPU residency); a prefetch
  returns `NV_OK` early around a system sleep or a GPU VA space's removal or replacement, or `NV_ERR_RC_ERROR` after a
  TLB invalidate that timed out; a prefetch to the CPU
  returns `NV_ERR_NO_MEMORY` where stock returns `NV_ERR_INVALID_ADDRESS`; a prefetch races a `cudaFree` of its
  semaphore's pool or a mapping over the same span.
- **Code:** `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_hmm_migrate_api`, `nv_rs_uvm_hmm_migrate_gpu_range`,
  `nv_rs_uvm_hmm_migrate_stop`, `nv_rs_uvm_hmm_migrate_gpu_page`, `nv_rs_uvm_mm_notifier_ensure`,
  `NV_RS_UVM_HMM_MIGRATE_TRIES`, comment `stock divergence SD-172`); `kernel-open/nvidia/entry_gate.c`
  (`nv_rs_gate_closing`);
  `kernel-open/nvidia/hmm_adapter.c` (`nv_rs_hmm_make_resident_cpu`, `nv_rs_hmm_vma_eligible_range`); test
  `tests/kernel-module-gate/test_uvm_hmm_migrate_gpu.py`;
  `src/nvidia/kernel/uvm_node.rs` (`nv_rs_uvm_hmm_migrate_target`, `nv_rs_uvm_hmm_migrated_prepare`,
  `nv_rs_uvm_hmm_migrated_map`, `nv_rs_uvm_hmm_migrated_check`, `nv_rs_uvm_file_semaphore_serial`, `nv_rs_uvm_file_semaphore_release`);
  `src/nvidia/src/uvm/va_space.rs` (`VaSpace::migrate`).
- **Status:** open (the per-page migration and its CPU fallbacks).

### SD-173: a push on the UVM kernel channel is waited for 4 s, not until it completes

- **Stock:** `uvm_push_wait` waits in `uvm_tracker_wait` / `wait_for_entry_with_spin` (`uvm_tracker.c:301-360`,
  open-gpu-kernel-modules 615.71.09) for as long as the entry takes. It stops early only on an error of the channel
  (`uvm_channel_check_errors`, the RC notifier) or once a global fatal error is set (`uvm_global_set_fatal_error`,
  `uvm_channel.c:2122`). The replayable buffer stays registered until `uvm_parent_gpu_fault_buffer_deinit`.
- **nvdriver:** a push is waited for `PUSH_TIMEOUT_US` (4 s, `GPU_TIMEOUT_DEFAULT` in graphics mode) and then
  fails with `ETIMEDOUT`: the channel's port takes no push any more (`ready` cleared, klog "uvm kchan: push not
  completed"), the GPU's pageable-fault service is withdrawn (`uvm_r620::kchan_broken`), the R620 pass ends early,
  and later passes skip the GPU. Its buffer stays registered until the GPU's teardown (`uvm_r620::unlink`).
- **Why:** the wait holds the GPU's producer mutex and the fault service mutex (before #2071 step 2b also the RM API
  node lock); an endless wait would stop every later push on that GPU and every later pass, and the UVM kernel channel
  has no RC notifier here that would end it.
- **Stock's likely reason:** a hung channel is reported by RC, which then sets the channel error the wait checks.
- **Suspect it when:** after "uvm kchan: push not completed" a GA10x/AD10x GPU's replayable faults are no longer
  serviced (a faulting program waits, `UVM_PAGEABLE_MEM_ACCESS` reports 0 again) where stock would still be waiting.
- **Code:** `src/nvidia/kernel/uvm_kchan.rs` (`PUSH_TIMEOUT_US`, `push_locked`, comment `stock divergence SD-173`);
  `src/nvidia/kernel/uvm_r620.rs` (`kchan_broken`).
- **Status:** open.

### SD-174: a replayable fault buffer whose REGISTER got no answer keeps its pages

- **Stock:** `kgmmuFaultBufferReplayableAllocate_IMPL` (`kern_gmmu.c:1284-1295`, open-gpu-kernel-modules 615.71.09)
  frees the buffer's memory on any failure of the `NV2080_CTRL_CMD_INTERNAL_GMMU_REGISTER_FAULT_BUFFER` control,
  a timeout included. It sends no UNREGISTER and does not check whether GSP-RM took the buffer.
- **nvdriver:** a REGISTER that GSP-RM refused with its own status frees the pages as stock. One without an answer
  (`RegisterFail::NoAnswer`: no control header, or `NV_ERR_TIMEOUT`) keeps them (`gsp_holds`): the GPU services no
  fault in that GSP-RM session, its teardown sends the UNREGISTER (`uvm_r620::unlink`), and the pages go once
  GSP-RM confirmed it, or once GSP-RM is confirmed stopped (`after_gsp_stop`); a GPU retired without that keeps them
  allocated and DMA-mapped (`abandon`).
- **Why:** without an answer GSP-RM may have taken the buffer; freeing pages it may still write lets it write into
  memory the kernel has given to someone else.
- **Stock's likely reason:** guess: a control that timed out is treated as one that failed everywhere in CPU-RM.
- **Suspect it when:** klog has "uvm r620: REGISTER_FAULT_BUFFER failed (kind, value)" with kind 6 and the buffer's
  system memory stays allocated until the GPU goes.
- **Code:** `src/nvidia/kernel/uvm_r620.rs` (`link`, comment `stock divergence SD-174`; `unlink`, `after_gsp_stop`,
  `abandon`).
- **Status:** open.

### SD-175: the R620 fault service is one mutex for all GPUs, and some passes keep the RM API node lock

- **Stock:** each GPU's replayable bottom half takes that GPU's ISR lock (`uvm_parent_gpu_replayable_faults_isr_lock`,
  `UVM_LOCK_ORDER_ISR`, open-gpu-kernel-modules 615.71.09) and no RM API lock; its pushes take the channel pool's
  lock (`UVM_LOCK_ORDER_CHANNEL`) to submit and not while they wait.
- **nvdriver:** every GPU's pass, the publication of its buffer and its instance table take one
  `nv_rs_uvm_r620_fault_mutex` (`Lock::FaultService`), and a push holds its GPU's producer mutex across its wait
  (#2071 steps 2a and 2b; one producer mutex per GPU since the follow-up to #2708, so a push waited for on one GPU
  holds up no push on another, only the other GPUs' passes through the fault service mutex). The fault poll worker runs the pass without the RM API node lock, except for a GPU whose
  UVM kernel channel has USERD in video memory (the sysmem USERD fell back, klog "uvm kchan: userd (in sysmem, addr,
  reason)" with 0): its pushes write GP_PUT through the stateful BAR0 window, so its pass runs in the worker's part
  under that lock. Until #2071 step 2c a GPU in mode 3 (`uvm_r620_faults=3`) is passed only when the worker gets
  `nv_rs_uvm_lock` (tried, not waited for).
- **Why:** the BAR0 window is the RM API node's; HMM's deferred pages and the page trees are under `nv_rs_uvm_lock`
  until step 2c gives them their own lock; one mutex keeps the instance table and the slots simple.
- **Stock's likely reason:** its bottom halves run per GPU on their own work items.
- **Suspect it when:** one GPU's replayable faults are serviced late while another GPU's pass waits for a push;
  mode 3 faults wait while UVM ioctls keep `nv_rs_uvm_lock` busy; RM API calls stall behind the fault worker on a
  GPU whose USERD is in video memory.
- **Code:** `src/nvidia/kernel/uvm_r620.rs` (module doc, comment `stock divergence SD-175`; `poll`);
  `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_fault_work_fn`, `nv_rs_uvm_r620_fault_mutex`).
- **Status:** open.

### SD-252: the UVM device has no `nvidia-uvm-tools` minor, and a failure to make it does not stop the load

- **Stock:** `uvm_init` takes one major for minor 0 (`nvidia-uvm`) and minor 1 (`nvidia-uvm-tools`, own file
  operations) and fails the module load when either cannot be made (580.178.04 `uvm.c` `uvm_chardev_create`,
  `uvm_tools.c` `uvm_tools_init`; the same in 620.73.04).
- **nvdriver:** reserves both minors under stock's name and serves only minor 0. The commands of the tools node are
  answered on the UVM file (`TOOLS_NODE_COMMANDS`). When a step fails, `/dev/nvidia-rs-uvm` is a misc device and the
  load goes on.
- **Why:** NVML and CUDA only compare the numbers of both nodes with the major in `/proc/devices`; they do not need a
  tools node that opens. The misc device worked before; the right number saves them a run of `nvidia-modprobe` at every
  start.
- **Stock's likely reason:** Guess: a profiler or debugger opens the tools node and passes the UVM file of the process
  it watches (`uvmFd`), so the two need different file operations.
- **Suspect it when:** a profiler or debugger gets `ENXIO` from `/dev/nvidia-uvm-tools`, or every start of an NVML or
  CUDA program runs `nvidia-modprobe` and klog has "no nvidia-uvm character device".
- **Code:** `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_chardev_create`, comment `stock divergence SD-252`),
  `src/nvidia/src/uvm/ioctl.rs` (`TOOLS_NODE_COMMANDS`).
- **Status:** open.

### SD-4359: `UvmPmmPool` and `BlockResidency` carry persistent per-page clean-zero tracking across partial chunk use (planner awaiting integration)

- **Stock:** 580.178.04 `kernel-open/nvidia-uvm/uvm_pmm_gpu.h:257-263` tracks chunk cleanliness as an
  allocation-time chunk-provenance property, and `kernel-open/nvidia-uvm/uvm_va_block.c:2802-2803,2819-2846,2918-2933`
  consumes that provenance during population while handling already-populated chunks and discards separately.
- **nvdriver:** `UvmPmmPool` preserves a per-slot `free_zero` bit through min-heap operations
  (`push_refilled_clean` / `pop_chunk_with_zero`, while legacy `push_refilled` and `pop_chunk` stay
  fail-closed), and `BlockResidency::vram_zero_pages` carries a persistent per-page clean-zero bitmap across
  partial chunk use (including CE-scrubbed refills). `plan_make_resident_gpu_into` skips CE zeroing for
  nowhere-resident pages whose clean bit is still set. Clean bits are cleared fail-closed on
  `apply_residency_gpu`, `apply_map_gpu_vid`, `clear_vram_zero`, `take_vram_chunk`, `apply_detach_vram_chunk`,
  `mark_lost_on_session_stop`, `apply_teardown_complete`, and `init_in_place`, and checked in
  `check_invariants`. No kernel executor consumes `CePopulateAndWait` on `master` yet; any future executor
  wiring `CePopulateAndWait` must call `clear_vram_zero` on all potentially written destination pages before
  submission, must never drop CPU residency while leaving potentially dirty VRAM pages marked clean, and on
  ambiguous completion must keep the block quarantined without calling `apply_detach_vram_chunk` unless GPU
  mappings have first been revoked and any other live GPU-resident pages on that chunk have been preserved
  (or no other GPU-resident pages exist on the chunk).
- **Why:** avoiding redundant CE `memset` passes on already-scrubbed 2 MiB VRAM chunks cuts GPU migration
  latency and CE bandwidth once the managed-memory executor is wired.
- **Stock's likely reason:** guess: stock resolves zero-chunk eligibility at chunk population time in
  `uvm_va_block.c:2802-2846` rather than through a pure planner/state split with persistent per-page clean
  bits.
- **Suspect it when:** a future managed-memory CE executor skips zeroing a VRAM page that received partial
  writes before a failed copy, or `BlockResidency::check_invariants` returns `InvalidVramZeroPages`.
- **Code:** `src/nvidia/src/uvm/managed.rs` (`UvmPmmPool::free_zero`, `BlockResidency::vram_zero_pages`,
  `apply_vram_chunk_clean`, `clear_vram_zero`, `plan_make_resident_gpu_into`, comment
  `stock divergence SD-4359`), `src/nvidia/src/uvm/managed_tests.rs`
  (`uvm_pmm_pool_preserves_clean_zero_bit_across_min_heap_ops`,
  `clean_vram_chunk_skips_zeroing_and_clears_used_pages`).
- **Status:** open (planner awaiting kernel executor integration).

### SD-4855: `Map2M` invalidates at `INVALIDATE_DEPTH = 0` (`UP_TO_PDE3`) and can combine a copy barrier with the PDE0 merge in one push

- **Stock:** 580.178.04 `block_gpu_map_to_2m` / `block_gpu_pte_merge_2m` (`uvm_va_block.c:6681-6807`) flushes each
  targeted 2 MiB PDE0 merge through `tlb_batch_flush_invalidate_per_va` (`uvm_tlb_batch.c:47-78`) with depth
  `page_table_depth(max_page_size)` (`page_table_depth_ampere`, `uvm_ampere_mmu.c:39-48`: depth `3`, `UP_TO_PDE0`,
  for 2 MiB), and keeps CE copy pushes separate from the PTE-batch merge sequence (acquiring trackers between them).
- **nvdriver:** `uvm_push::Map2M::encode` (pure encoder awaiting kernel consumer integration) passes
  `INVALIDATE_DEPTH = 0` (`UP_TO_PDE3`, matching stock's page-tree teardown depth in `uvm_mmu.c:1210`) on both
  targeted 2 MiB TLB invalidates, and offers an `after_copy: bool` parameter that prepends
  `wfi_membar(Membar::Gpu)` so a preceding video-memory CE copy and the PDE0 merge can share one push.
- **Why:** per-VA invalidates clear PDE caches covering the specified VA range from `depth` down
  (`uvm_hal.h:132-144`). Using depth `0` also flushes any stale upper directory entry above the 2 MiB window; if an
  upper directory was linked without yet being invalidated (for instance after an earlier OOM while allocating the
  page table below it), depth `3` could leave the GPU faulting on the window without end. Combining the copy
  barrier and merge into one push avoids an extra push/kick round-trip once wired for video-memory populates.
- **Stock's likely reason:** guess: stock tracks newly linked directories and invalidates them separately in
  `uvm_mmu.c:722,806`, so its per-VA 2 MiB merge only needs `UP_TO_PDE0` (`depth = 3`) to avoid unnecessary
  upper-directory cache misses, and keeps copy and PTE-batch helpers decoupled via tracker dependencies.
- **Suspect it when:** a future consumer of `Map2M` sees elevated upper page-directory cache misses after 2 MiB
  merges, or passes `after_copy = true` after a sysmem copy (where `Membar::Gpu` is insufficient and `Membar::Sys`
  is required) or uses `Map2M` for a REVOKE operation instead of MAP.
- **Code:** `src/nvidia/src/gpu/uvm_push.rs` (`INVALIDATE_DEPTH`, `Map2M`, `Map2M::encode`, comment
  `stock divergence SD-4855`), `src/nvidia/src/gpu/uvm_push_tests.rs`.
- **Status:** open (pure encoder awaiting kernel consumer integration).

## GSP

### SD-243: mapped memory of idle programs moves to system memory when another program needs room

- **Stock**: UVM never moves an external mapping (580.178.04 `uvm_migrate.c`, `uvm_va_block.c`, `uvm_pmm_gpu.c` and
  `uvm_suspend.c` do not handle external ranges): `cuMemAlloc` memory stays in video memory until freed, and a request
  that finds no room fails. Stock stops channels around a page directory change only for channels of the UVM session's
  own client (`nvGpuOpsDisableVaSpaceChannels`, `nv_gpu_ops.c`).
- **nvdriver**: with `gtt=1 gtt_evict=1 gtt_evict_mapped=1` (all off by default) a request that finds no room first
  moves the oldest memory of other idle programs whose only users are its handle and its mappings in one GPU VA space. A
  program is idle when it has channels on the GPU and for 5 s none of them, those of its process and of the RM client
  that owns the memory, was busy in its status register or got new work (`GP_PUT`). With the option on, all channels are
  sampled once a second while there are any, and again for each move. A channel that cannot be read, also one whose
  USERD is in system memory, keeps its program's memory in place. GA10x has the status in the channel RAM of each runlist;
  on GA100, Ada and later its busy bit is not measured, so nothing moves there. Nor does memory in a space that another RM client holds, whose channels
  nobody has judged. All channels of that space stop (`NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS`),
  the memory is copied, its page table entries are written again, the channels start. Once a second, memory that moved
  returns in the same way when a channel of its program was seen in use and there is room: to its old place if that is
  free, else to any other one, in several pieces if it must. After
  256 MiB, which the last object may exceed, the rest waits for the next second. Nothing else moves for it, so two
  programs in use take no memory from each other. Memory that `gtt_evict=1` moved while nothing mapped it returns in the
  same way once CUDA has mapped it again, whatever its size, so a large object can hold up its program for
  longer. On GV100, GA100, Ada and later, where nobody can tell that a program works, it stays in system
  memory. After CUDA has unmapped it, also with `gtt_evict=1` alone, the next RM map (`NVOS46`) can bring it back, but
  only to its old place. No memory returns after a try to bring it back has failed, be it the copy or the page table
  entries (it would hold up the memory after it), or after it got a user other than its mappings in one GPU VA space.
  No request above 8 GiB moves mapped memory, no mapped object above 8 GiB moves, and one request moves at most
  64 objects. Only what the free memory lacks moves, also when others take what became free meanwhile, nothing more once
  others have made room, and nothing when
  all that can move is not enough. The copy goes in parts of 32 MiB. Between two parts other programs make their
  driver calls, while those of the process that owns the memory wait for the end, as its channels do: 0.45 s for a
  block of 4.35 GiB, and as long for its return. The move is given up, and the memory stays where it was, when the
  memory gets another user or a mapping meanwhile, also one that goes again, when a control starts a channel of its
  space, when another process makes a driver call for its client, when the memory or its mappings are no longer the
  same at the
  end, or when the UVM lock stays busy for more than 2 s then. The old system pages are freed after the return. New
  ones take another 0.8 s, got and mapped for the GPU before the copy while others can make driver calls; what moves is chosen again after that. If that has another size, or the GPU was removed and probed
  again meanwhile, the pages are freed and got again, once. Memory in several pieces moves too, one copy for each. If it
  moved while nothing mapped it, only one free range at the place of its first piece takes it back. A request that could not use system memory
  instead moves nothing. libcuda's own buffers stay:
  those with a handle up to the client's highest when it ended its context creation
  (`NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL`); nothing of a client moves before that. A later context, also one on
  another GPU, makes all memory that the program had by then stay too. The rule relies on libcuda counting its handles
  up. Memory that a program without a CUDA context mapped through the RM API alone (`NVOS46`: Vulkan and OpenGL) moves
  under the same rules when every mapping can be written again: all in one VA space, whose other holders are idle
  programs too, made with a known page kind, and without a CPU mapping, export or ContextDma. Up to 2 MiB it stays: so
  large are the libraries' own buffers. Depth and stencil buffers move with their page kind, compressed memory
  does not. A mapping made while the memory is away keeps it in system memory. If it is not
  certain which copy the entries point to, the channels stay stopped and both copies stay allocated
  until the module is unloaded, nothing else in the space moves, and UVM maps nothing new in it. A control
  by which a program would start a channel there (`NVA06F`/`NVA06C_CTRL_CMD_GPFIFO_SCHEDULE`,
  `NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS`), also a new one, fails with `NV_ERR_INVALID_STATE`; the one for a group fails for every
  group of a client that has a grouped channel there. When the
  firmware refuses to start them (kernel log: `could not stop or start the channels of a VA space`), the start is tried
  again after 1, 2, 4 to 64 s and then every 64 s, and their memory does not move meanwhile.
  What a memory mapper (class `0xfe`, sparse Vulkan resources) has bound counts as mapped by the RM API and moves too.
  `nv_rs_p2p_get_pages` and the raw BAR1 export are refused already with `gtt_evict=1`, since nothing would keep their
  memory in place. A dma-buf export keeps its memory in place; one of memory that is away fails with
  `NV_ERR_NOT_SUPPORTED` until it has returned.
  `/proc/driver/nvidia/gpus/<address>/memory`, which stock does not have, shows the free memory and, apart from it, the memory of idle processes other than the reader's that could move (`Movable`), by the
  last sample. It is `unknown` while
  the UVM lock is busy, the copy engine is not ready, freed memory could not be zeroed or kernel memory is short; until
  the module is loaded again if the count of an object's mappings found no kernel memory, when the object or a mapping was made. It is a sum: a request above
  `MoveMaxRequest` moves nothing. The lines `Stays...` show the rest of the programs' video memory by the reason why it
  stays (`Stay` in `rmapi/memory.rs`), each memory once, however many handles it has. A smaller one moves whole objects, at most 64, until it is covered, so the last one
  can take the total above the request. Memory that nothing has mapped is
  not in `Movable` but in `StaysUnmapped`. On a Quadro GV100 (`0x1dba`) or Tesla V100 PCIe 16 GiB (`0x1db4`)
  with an active pre-GSP runtime, the file reports the client heap's total, free and largest-free space
  from the same publication as sysfs. Both total and free exclude firmware reserves. It reports
  `Movable: unknown` and a zero `MoveMaxRequest`. A cold, stopped, suspended or lost runtime and a missing
  or concurrently updated snapshot yield `# unavailable`.
  Other pre-GSP GPUs also show `# unavailable`. The same two PCI IDs expose effective VRAM capacity, client heap
  counts and a snapshot revision under `nvdriver/vram_*`. Stock has no such PCI attributes (580.178.04 `nv-pci.c`, `nv_pci_driver`).
  These let a monitor read a consistent sample without waking a GPU or opening an RM client. A read during
  retirement or publication can return `ENODATA`. Stock likely expects memory queries through RM instead.
  `HEAP_FREE`, and so `cuMemGetInfo`, does not count movable memory.
- **Why**: more than one program can use more video memory than the card has, as on Windows.
- **Stock's likely reason**: guess: such memory may have been handed to a peer device by its physical address, so stock
  treats all of it as pinned.
- **Suspect it when**: a CUDA program becomes much slower after a pause of some seconds in which another one started; a
  program hangs right after another one allocated (channels that were not started again); a page fault in a program
  whose memory was moved; short stalls once a second in a program that works again after a pause.
  A monitor gets `ENODATA` from `nvdriver/vram_*`, or `/proc/driver/nvidia/gpus/<address>/memory` shows
  `# unavailable`, while the runtime is cold, stopped, suspended or lost.
- **Code**: `src/nvidia/kernel/uvm_node.rs` (`commit_move`, comment `Stock divergence SD-243`),
  `src/nvidia/kernel/rmapi_node.rs` (`evict_mapped`, `return_mapped`, `copy_in_parts`, `with_mapped_eviction`, `rewrite_rm_mapped`, `nv_rs_rmapi_memory_report`), `src/nvidia/kernel/gsp_route.rs`
  (`rewrite_dma_maps`, `refuse_uncertain_start`), `src/nvidia/kernel/ga10x_objects.rs` (`starts_channel`), `src/nvidia/src/rmapi/gpu.rs`
  (`begin_move`, `begin_return`, `copy_part`, `commit_move`, `video_by_stay`, `must_stay_stopped`), `src/nvidia/src/gpu/channel_idle.rs`,
  `src/nvidia/src/rmapi/node.rs` (`complete_mem_mapper_dma_map`, `unbind_mem_mapper`),
  `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_hold_out`, `nv_rs_proc_gpu_client_vram_show`) and `kernel-open/nvidia/pci_driver.c`
  (`nv_rs_emit_vram`).
- **Status**: Open. Run on an RTX 2080 with 580.178.04 firmware (2026-12-23): two CUDA programs with 11 GiB on the 8 GiB
  card, 15 blocks of 256 MiB moved from the computing one, all data correct, and neither program stands still. A round
  over a moved block takes 24 instead of 1.4 ms. The failure paths ran in host tests only. That run was before the idle
  rule. With it, 14 + 20 blocks: 5 blocks moved from an idle program, none from one in a kernel of 11 s or from one with
  a short kernel every 0.5 s; there the request spilled. One request of 1 GiB moved four blocks of an idle program in
  0.2 s. The return (2026-12-25): after the second program had freed its memory, all 5
  blocks came back within 5.6 s of the first one's next kernel, and all 8 after requests of 1 GiB within 8.6 s; a round
  then took 1.4 ms again. With 620.73.04 firmware (2026-12-25, build with #1818): 5 of 14 blocks that moved while unmapped
  came back within 5.2 s after the other program had freed its memory; before the fix they stayed.
  Same firmware and #1818 (2026-12-26), one run each: 5 to 6 blocks of 512 MiB of an idle CUDA, Vulkan or OpenGL program
  moved for a second one, with a color image, a texture, a render target and 32-bit float depth buffers, and all came
  back after use, all data correct. llama.cpp with an 8B model (one block of 4.35 GiB): it left for a CUDA program and
  came back, and it started beside an idle one with 5 GiB, of which 6 blocks of 512 MiB left. Same answers, 75 tokens
  per second; 2.7 from system memory. While an NVMe drive read into a block through a dma-buf (2026-12-27), a program
  without GPU work and so idle, 4 other blocks moved and that one stayed; after the export had ended it moved too.
  The copy in parts (2026-12-31, 620.73.04 firmware, build with #1818): while the block of 4.35 GiB of
  llama.cpp moved, the longest wait of another program for the driver was 23 ms on the way out and 13 ms on the way
  back, after 0.35 s before. A part held the lock for 2.6 ms, once for 36 ms at the begin of a return; the page table
  entries of 512 MiB of graphics memory for 21 ms. The owner got work or was killed in the middle of moves in both
  directions: all data correct, all memory free at the end. Games and the desktop were not tried.

### SD-55: DMA buffers never start at an address that looks like a failed register read

- **Stock:** 580.178.04 and 620.85.02 write the address of the LibOS arguments to the GSP falcon's `MAILBOX0/1`
  (`kgspProgramLibosBootArgsAddr_TU102`, `kernel_gsp_tu102.c:363` in 580, `:239` in 620) and that of the WPR metadata
  to SEC2's (`kgspExecuteBooterLoad_TU102`) without looking at the value. nouveau does the same.
- **nvdriver:** `nv_rs_dma_allocate` refuses a coherent buffer whose address has the low 32 bits
  `0xbad00000`-`0xbadfffff`, holds it, allocates again and then frees the refused ones. The window is
  `FLCN_BAR0_PRIV_PRI_ERROR_CODE`/`_MASK` (`flcnretval.h`), which contains `FLCN_CSB_PRIV_PRI_ERROR_CODE`
  (`0xbadfXXXX`). It gives up with `-ENOMEM` when memory runs out or after as many buffers as fit in 1 MiB, plus one;
  with the 32-bit coherent mask of a PCI GPU the second case cannot happen. This covers every buffer of that adapter,
  not only the ones whose address goes into a register. Only the start address is checked. Streaming mappings and the
  buffers of `gsp_dma_adapter.c` are not covered; their addresses reach the firmware through memory.
- **Why:** one boot of an RTX 2080 (TU104, 580.178.04 firmware) had the LibOS arguments at `0xbadfd000`. Booter Load
  ended with mailbox `0x15`, Booter Unload too, and the card needed a reboot. In the other 122 recorded boots
  Booter Load succeeded, none had such an address. The likely cause is that Booter reads `MAILBOX0` and takes the
  value for a failed read. Not proven: the Booter images are encrypted, the meaning of `0x15` is not known, and the
  address was not forced on hardware.
- **Stock's likely reason:** Guess: nobody noticed. Few boots get such an address.
- **Suspect it when:** a boot fails with `-ENOMEM` and dmesg shows `no DMA buffer of ... outside 0xbadXXXXX`. On a
  stock driver: Booter fails once with `0x15` and the next boot after a reboot works.
- **Code:** `kernel-open/nvidia/dma_adapter.c` (`dma_alloc_outside_pri_error`).
- **Status:** open.

### SD-171: `RMCTRL_FLAGS_COPYOUT_ON_ERROR` leaves `params` untouched on `NV_ERR_NOT_SUPPORTED`

- **Stock:** `rpcRmApiControl_GSP` (580.178.04 `rpc.c:11064`, `control.c:315`; 620.85.02 `nvidia.ko`
  `.text+0x421ac3..0x421c3c`) copies `rpc.params` back to the caller's parameter buffer for any non-zero RM status
  when the control is exported with `RMCTRL_FLAGS_COPYOUT_ON_ERROR` (`0x800`), including `NV_ERR_NOT_SUPPORTED` (`0x56`).
- **nvdriver:** `control_copies_params_on_error` copies complete error replies back for the `COPYOUT_ON_ERROR`
  `NV04_DISPLAY_COMMON` controls (`0x0073_0108`, `0x0073_1341`, `0x0073_1343`, `0x0073_1383`) on every non-zero status
  except `NV_ERR_NOT_SUPPORTED` (`0x56`).
- **Why:** when GSP-RM answers `NV_ERR_NOT_SUPPORTED`, `route_control_reply` returns `None` so the host RM layer can
  fall back to a native control handler, which reads `params` as the original caller request.
- **Stock's likely reason:** stock `rpcRmApiControl_GSP` has no second native fallback handler after GSP-RM refuses a
  GSP-routed control with `NV_ERR_NOT_SUPPORTED`.
- **Suspect it when:** a caller of `0x0073_0108`, `0x0073_1341`, `0x0073_1343` or `0x0073_1383` expects GSP-RM output
  fields to have been mutated inside `params` on an `NV_ERR_NOT_SUPPORTED` reply where no native handler took over.
- **Code:** `src/nvidia/src/gpu/ga10x_gsp.rs` (`control_copies_params_on_error`, `route_control_reply`),
  `src/nvidia/kernel/ga10x.rs` (`rm_control_reply`).
- **Status:** open.

### SD-40: giving GSP-RM up after three unanswered requests does less than stock

- **Stock**: `_kgspRpcRecvPoll` (580.178.04 `kernel_gsp.c`; `kgspRecvPoll_IMPL` in 615.71.09 and 620.85.02). The third
  RPC timeout marks the GPU for reset, sets `bFatalError`, so that every later RPC fails at once with
  `NV_ERR_RESET_REQUIRED`, and halts the GSP core for a register dump (`kflcnCoreDumpDestructive`). Every logged
  timeout (580.178.04), or the last one (615.71.09+), posts `NV2080_NOTIFIERS_GPU_UNAVAILABLE`. 615.71.09+ reads the
  limit from `RmGspRpcTimeoutGpuResetThreshold` and can switch the reaction off with `RmGspStallDetection`
  (on by default).
  On bare metal with default settings a reply is waited for 1.5 times the GPU's default timeout (580.178.04
  `kernel_gsp.c:2417`), which is 4 s in graphics mode and 30 s in compute mode (`os.c:2039-2045`): 6 s, or 45 s for
  every client while a compute object exists on the GPU. `GSP_INIT_DONE` uses the same poll (`kernel_gsp.c:5267`),
  so 6 s at a cold boot. Each logged timeout is a kernel log line `NVRM: Xid (PCI:...): 119, ...`
  (`GSP_RPC_TIMEOUT`, `kernel_gsp.c:2197`).
- **nvdriver**: the same count, mark and refusal, and the `GPU_UNAVAILABLE` event with info32 119, but no core dump and
  neither registry key. The event is posted by a deferred event pass under the RM API lock, after the waiting caller has
  released it; stock posts it inside the wait. It goes to the actions that were armed when the timeout was counted and
  still exist at the pass, through the events that exist then: a listener freed or disabled in between gets nothing, an
  event added in between to a subdevice that was armed gets it, a full event queue loses it, and a GPU torn down before
  the pass never posts it (one that slept through the pass posts it after the restore). The subdevice's bound notifier
  memory is not written (stock's `gpuNotifySubDeviceEvent` writes it first). It is always 119: the hardware-error and
  heartbeat checks that make stock skip it (580.178.04) or give another number (615.71.09+) are not there, nor is the
  `UCODE_RESET` that replaces it where TDR is supported. The mark is written only on chips with
  `gpuWritePBusScratch_TU102` (not GB10x and later). The count starts again when GSP-RM is booted again; stock keeps it
  as long as the `OBJRPC` lives.
  An ordinary reply is waited for 10 s (`RPC_TIMEOUT_MS`) and `GSP_INIT_DONE` for 15 s (`INIT_DONE_TIMEOUT_MS`),
  whatever runs on the GPU. The host's timeout path writes no Xid 119 line. A wait that runs out logs `rpc timeout
  (fn, seq, cmdq r|w, msgq r|w)`, or `gmc: rpc timeout (function, sequence)` on the GMC transport. A parked request
  (`lock_park`) that is out of time when it is collected logs neither: it is counted only when the queue was read
  to its end (`park_end`), and then the only line is the third count's `GSP-RM left too many requests unanswered
  (count)`.
- **Why**: this is the part that ends the 10 s wait of each later request under the RM API lock.
  The two wait lengths are fixed values present since the Rust GA10x port (`61f6529bf`), not taken from stock.
- **Stock's likely reason**: (guess) the dump and the event serve bug reports and monitoring tools.
- **Suspect it when**: a monitoring tool learns that GSP-RM died a moment later than on stock, or reads 119 where
  stock gives another number; either registry key has no effect; the kernel log has no `Xid (PCI:...): 119,` line
  after GSP-RM hung; three requests in a row to a hung GSP-RM take about 30 s to fail where stock's take about 18 s
  in graphics mode; the synchronous wait loses a reply that comes after more than 10 s where stock, with a compute
  object on the GPU, would still take it up to 45 s (a parked request can still accept a late reply if the queue
  scan reaches it during collection, see `park_collect`).
- **Code**: `Ga10xGsp::rpc_timed_out`, `RPC_TIMEOUT_MS` and `INIT_DONE_TIMEOUT_MS` in
  `src/nvidia/kernel/ga10x_gsp.rs`, `post_gsp_timeouts` in `src/nvidia/kernel/gsp_route.rs`.
- **Status**: Open.

### SD-180: a GPU whose DMA was revoked counts as gone for GSP-RM's RPCs

- **Stock:** `_kgspRpcSanityCheck` (580.178.04 `kernel_gsp.c:281`) refuses an RPC, and ends the wait for a reply after
  the status queue was drained (`:2458`), when the GPU is not attached or marked lost. It does not look at the GPU's
  DMA: `gpuCheckSysmemAccess` always returns true (`gpu.c:6034`). The wait for the suspend at the unload
  (`kgspWaitForProcessorSuspend_TU102`) ends early only when the GPU is in reset or not attached (`timeoutCheck`,
  `gpu_timeout.c:451`, and `_threadNodeCheckTimeout`, `thread_state.c:408`).
- **nvdriver:** both also end while the driver has the GPU's DMA revoked (`nv_rs_pci_revoke_bus_master_for_suspend`),
  although its registers may still read. Nothing is sent to it either. Bus Master is off then because a suspend found
  the GPU lost, or because a PCIe error came while its diagnostic node was being opened or the GPU was being suspended.
  It stays off until a resume or a slot reset succeeds.
- **Why:** GSP-RM reads its requests and writes its replies by DMA, so no reply can come. Each wait would only hold the
  RM API lock for up to 10 s.
- **Stock's likely reason:** guess: it has no such state. It marks the GPU itself lost (`gpu.c:5120`).
- **Suspect it when:** an RM call that was waiting for GSP-RM when the GPU was lost ends at once with an error, while
  the GPU's registers still read. Later calls do not get that far: the GPU's slot is quarantined by then.
- **Code:** `Ga10xGsp::gpu_gone` in `src/nvidia/kernel/ga10x_gsp.rs`.
- **Status:** open.

### SD-202: the wait for a GSP-RM reply sleeps after 1 ms, or after 50 us while another thread waits for the lock

- **Stock:** `_kgspRpcRecvPoll` (580.178.04 `kernel_gsp.c:2338`; `kgspRecvPoll_IMPL` in 620.73.04, `:3929`) loops over
  `osSpinLoop`, which is empty, until the reply or the timeout. It never sleeps. It yields the CPU when 2 s have passed
  since the thread entered RM or last yielded (`threadStateYieldCpuIfNecessary`, `thread_state.c:255`).
- **nvdriver:** spins for up to 1 ms, then polls with `usleep_range` of 20 to 25 us. While another thread waits for
  `nv_rs_rmapi_lock` it sleeps after 50 us. A thread that waits for another lock which the owner holds as well is not
  counted: the RM API lock of `gpu_owner.c` and the locks of the display module, which are taken before
  `nv_rs_rmapi_lock`, and `nv_rs_uvm_lock`, which is taken after it. The waits at boot, suspend and unload and for the
  memory scrubber go the same way (`poll_sleep`).
- **Why:** a thread that waits for a mutex spins along as long as the owner is on a CPU (`mutex_spin_on_owner`,
  `osq_lock`), so each waiter would use a core until the reply.
- **Stock's likely reason:** guess: most replies come within microseconds, and a sleep adds its wake-up to each.
- **Suspect it when:** controls that take longer than 1 ms come in steps of about 30 us; a control gets slower only
  while other threads use the GPU; or a second thread uses a core for up to 1 ms per control during display or UVM
  calls.
- **Code:** `src/nvidia/kernel/ga10x_gsp.rs` (`keep_rpc_spinning`, `poll_sleep`; comment `stock divergence SD-202`).
- **Status:** open.

### SD-59: GSP-RM's `NOT_SUPPORTED` for the ECC status is remembered

- **Stock:** 580.178.04 asks GSP-RM on every call. `0x2080_012f` (`QUERY_ECC_STATUS`) has flags `0x50158`
  (`g_subdevice_nvoc.c`): `ROUTE_TO_PHYSICAL`, neither `CACHEABLE` nor `CACHEABLE_BY_INPUT`, so
  `rmresControl_Prologue_IMPL` sends it. The control cache stores successful replies only (`rmapiControlCacheSet` is
  reached with `rmStatus == NV_OK`, `control.c`).
- **nvdriver:** the first `NV_ERR_NOT_SUPPORTED` (`0x56`) is remembered per GPU and per `flags` (< 8,
  `grRouteInfo == 0`, clean padding, and one of the three block sizes the releases send: 1,464, 1,664 or 1,824 bytes)
  until the driver state is torn down or GSP-RM answers any later `0x2080_012f` request successfully. Equal requests
  are answered `0x56` without an RPC until then. The cache never holds refusals and successful ECC replies (SD-60)
  together: an answer of one kind drops the other. The rule is the same on every route to GSP-RM, the 615+ pass-through
  included. A refusal of any other request is not remembered; its status is GSP-RM's as well. That includes thermal events (`0x2080_8546`):
  nothing shows that their support stays the same for the session.
- **Why:** NVML, Vulkan and CUDA start-up repeat the query, and each one costs a GSP round trip. ECC support does not
  change without a GPU reset.
- **Stock's likely reason:** guess: a refusal is not a cacheable result in its design, and the answer is GSP-RM's.
- **Suspect it when:** `nvidia-smi` or NVML reports ECC as not supported for the whole session although stock reports a
  value, above all when the first query came early during bring-up.
- **Code:** `src/nvidia/src/gpu/rm_ctrl_cache.rs` (`lookup`, `note_answer`, `note_ecc_answer`),
  `src/nvidia/kernel/gsp_route.rs` (`pre`, `forward_r620_resized_gsp`, `finish_gmc_pass_through`).
- **Status:** open.

### SD-60: successful GR info, class list and all-disabled ECC replies are reused

- **Stock:** 580.178.04 marks none of these commands `CACHEABLE` (`0x400`) or `CACHEABLE_BY_INPUT` (`0x20000`):
  `0x2080_1201` / `0x2080_1228` (`GR_GET_INFO`, `_V2`) have flags `0x118` / `0x10118`, `0x0080_0292`
  (`GPU_GET_CLASSLIST_V2`) `0x1010b`, `0x2080_012f` (`QUERY_ECC_STATUS`) `0x50158`
  (`src/nvidia/src/rmapi/control_table.rs`). Its handlers run on every call; the ECC query goes to GSP-RM
  (`ROUTE_TO_PHYSICAL`).
- **nvdriver:** the first complete successful GSP-RM reply is kept per GPU until the driver state is torn down and
  answers later equal requests without an RPC:
  - GR info per index, only for the default route (`grRouteInfo == 0` in the request and in the reply) and only once
    MIG is confirmed to be off; dropped, and no longer kept, once MIG becomes active. While the MIG state is unknown
    every request is asked, because with MIG the default route names the client's own GR instance. MIG is off when it
    does not exist on the GPU, which boot decides as stock does (`PDB_PROP_GPU_MIG_SUPPORTED`: the chip list in
    `g_gpu_nvoc.c`, then `bIsMigSupported` of GSP-RM's static info, `gpuValidateMIGSupport_KERNEL`), or when a
    client's `GPU_SMC_MODE` query (`0x2080_0102` index `0x2a`, in the 580, 610 or 620 size) is answered unsupported or
    disabled;
  - the class list, shared by `0x0080_0201` and `0x0080_0292`; not dropped when MIG becomes active;
  - ECC status per `flags` (< 8) and buffer size (1,464, 1,664 and 1,824 B, so also the resized 595 and 620 requests), only
    when every unit reports ECC disabled with zero counters. With ECC enabled each request is asked. A refusal, or a
    reply that reports ECC enabled or a count, or a success without a readable reply, drops every ECC reply kept so
    far, whatever its size and `flags`. So does a reply whose `flags` or `grRouteInfo` are not those of a request that
    could be kept (`flags` < 8, default route, output bytes zero): stock's handler (`_nv057872rm` / `_nv031075rm`)
    writes neither, so it answers something else. It goes to the caller and is not kept. For any other request of one
    of these sizes the two fields are not compared: its reply is never kept, and an all-disabled one leaves the older
    all-disabled replies in place. A successful reply of any other size drops them.
- **Why:** Vulkan, CUDA and NVML start-up repeat these queries, and each one costs a GSP round trip. The replies
  describe the chip, or a state (ECC) that changes only with a GPU reset.
- **Stock's likely reason:** guess: its own handlers for GR info and the class list are cheap, and ECC counters are live.
- **Suspect it when:** a GR unit count or the class list differs from stock or stays the same after a configuration
  change without a driver reload, or ECC is still reported as disabled after it was enabled.
- **Code:** `src/nvidia/src/gpu/rm_ctrl_cache.rs` (`try_get`, `try_get_info`, `note_answer`, `mig_allows_info`,
  `ecc_status_all_disabled`, `ecc_block_key`), `src/nvidia/src/gpu/chip_arch.rs` (`may_have_mig`),
  `src/nvidia/kernel/ga10x.rs` (`static_info`), `src/nvidia/kernel/gsp_route.rs` (`gr_info_v2_cached`,
  `class_list_v2`, `forward_r620_resized_gsp`).
- **Status:** open.

### SD-93: with `ga10x_gsp=0`, MAP_MEMORY_DMA is forwarded to GSP-RM

- **Stock:** on a GSP GPU, CPU-RM writes the page tables itself (`virtmemMapTo_IMPL`). It sends the RPC
  `MAP_MEMORY_DMA` only when the split VA space management is off (580.178.04 `inc/kernel/vgpu/rpc.h:154`), and it is
  on unless `RMSplitVasMgmtServerClientRm` says otherwise (`gpu_registry.c:171-182`). CPU-RM applies `flags2` (GPU
  cache snoop) and checks `kindOverride` before it maps. The 580 RPC carries neither. The 620 RPC
  (`rpcMapMemoryDma_v2C_05`) carries the PTE kind at 0x24.
- **nvdriver:** the older session path (`gsp_bringup::forward_escape`, only with `ga10x_gsp=0`) sends the RPC in the
  580 layout for each `NV_ESC_RM_MAP_MEMORY_DMA`. `flags2` and `kindOverride` are dropped without an error, also with
  `gsp_abi=620`. `NV_ESC_RM_UNMAP_MEMORY_DMA` (`0x58`) is not forwarded: GSP-RM keeps such a mapping until its objects
  are freed. The default path (`gsp_route.rs`) maps on the CPU side as stock does.
- **Why:** that path passes a session's RM calls on to GSP-RM instead of doing CPU-RM's part of them.
- **Stock's likely reason:** guess: CPU-RM owns the client's page tables, so a map needs no round trip.
- **Suspect it when:** with `ga10x_gsp=0`, a map is refused by GSP-RM, or a mapping that asks for a PTE kind or a snoop
  mode shows corrupt data.
- **Code:** `src/nvidia/kernel/gsp_bringup.rs` (`forward_escape`, `0x57`).
- **Status:** open.

### SD-285: GSP-RM's utilisation samples name their process by a token, not by a kernel `struct pid`

- **Stock:** when CPU-RM makes a user client's root on GSP-RM it sends the client's `ProcID` and its `pOsPidInfo`, a
  kernel pointer to the `struct pid` taken when the client was made (`NV0000_ALLOC_PARAMETERS.pOsPidInfo`,
  `cl0000.h:51`; `NV_RM_RPC_ALLOC_SHARE_DEVICE_FWCLIENT`, 580.178.04 `rpc.h:67-76`, 620.85.02 `rpc.h:69-78`;
  `rmclientConstruct_IMPL`, 620.85.02 `client.c:130-133`; `os_get_pid_info`, 620.85.02 `os-interface.c:3026-3033`). GSP-RM
  gives it back in the samples of `0x20802096` (`pOsPidInfo` of `NV2080_CTRL_PERF_GPUMON_ENGINE_UTIL_SAMPLE`,
  580.178.04 `ctrl2080perf.h:479`), 0 for a kernel client: CPU-RM passes it straight to `osFindNsPid` (`pid_vnr`) as its
  own `struct pid *`. For a caller outside the init PID namespace CPU-RM uses it to name the process in the caller's
  namespace; 620 also gives -1 for a process the caller cannot see and returns no pointer (`kern_perf_ctrl.c:41-70` and
  `:128-174` of 620.85.02; 580.178.04 `kern_perf_ctrl.c:95-172` only translates, and only outside the init namespace). A
  sample without a pointer is left as it is.
- **nvdriver:** the root carries the `ProcID` and, in `pOsPidInfo`, a token: a number counted up for each root with a
  process, never reused, never an address (0 for a root of `KERNEL_PID`). The root's slot keeps the token and a counted
  `struct pid` of the process, the caller's own when it made the client (as stock), else the process that has the
  client's number when the root is made; it drops the reference when the root's mirror goes. After GSP-RM's reply a
  sample's token is looked up among the live roots of the GPU and its `struct pid` translated (`pid_vnr`); a token that
  names no root (its client was freed) is a process the caller cannot see. The rules of 580 and 620 are those of stock,
  by the release the caller's file negotiated.
- **Why:** a kernel pointer would reach a firmware that has no use for it but to give it back, and 580 returns it to
  user space. The token gives the same answer while the root lives.
- **Stock's likely reason:** guess: the samples have a field for the identity and the `struct pid` was at hand.
- **Suspect it when:** a caller in a container sees no process (-1) for a sample of a client that was freed while its
  sample was still in GSP-RM's ring (stock names it by the `struct pid` it kept, possibly freed by then); or a 580 caller
  sees a small number in `pOsPidInfo` where stock shows a kernel address; or a root made by a process other than the
  client's, after the client's process exited and its number was reused, names the new process.
- **Code:** `src/nvidia/src/rmapi/util_log.rs` (`sanitize_pids`, comment `stock divergence SD-285`),
  `src/nvidia/kernel/gsp_route.rs` (`ensure_client`, `token_ns_pid`, `RootSlot`, `gpumon_samples_reply`),
  `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_os_get_pid`, `nv_rs_rmapi_os_put_pid`, `nv_rs_rmapi_os_pid_ns_nr`).
- **Status:** open.

### SD-1934: GSP logs go to a host mirror, not to the kernel log
- **Stock:** `kgspDumpGspLogs` decodes LibOS log records into the RM log (nvlog / dmesg with `NVreg_EnableGpuFirmwareLogs`).
- **nvdriver:** copies the raw rings at the same points, and once more at teardown, into a fixed 128-ring host mirror,
  read out by tools; nothing at frame rate reaches dmesg. The mirrors stay readable through debugfs after GSP-RM
  teardown until the GPU is removed or the next boot attempt sets up its log buffers, which drops them even if that boot
  then fails: save them before a reload or another attempt. Opening the GPU's device file and resume can start a boot
  too, so stop the GPU's clients first when the log matters. A saved copy of a mirror can hold unmarked newer data too:
  the driver may copy new records into it between two chunks of the read.
- **Why:** dmesg cannot take the volume during modesets; decoding happens offline (`tools/gsp_log_decode.py`,
  `tools/gsp_log_sites.tsv`).
- **Stock's likely reason:** guess: the RM log is what a bug report contains, and the RM has the format strings at hand.
- **Not mirrored:** a GMC profile (`LOGS_GMC`, eight rings, would cost 64 MiB of mirrors per GPU) and a ring
  whose mirror could not be allocated. There debugfs serves the live ring: only the last ring's worth (64 KiB,
  4 KiB for LOGROOT/LOGRMON), `lost` stays 0 whatever was overwritten, and nothing is left once GSP-RM is torn
  down. Slots overwritten during a read are marked per chunk of the read only, so a saved copy can hold newer data
  that is not marked: decode the debugfs file itself where possible (`tools/gsp_log_decode.py`). At teardown such a
  ring drops out of the stream and the mirrors behind it move up. A sequential read that spans the teardown fails with
  `ESTALE` and gets nothing of the chunk that noticed it. Keep the complete rings read before that, marked as an
  incomplete capture, as `gsp_log_decode.py` does: a live ring among them cannot be read again. Then read the file again
  from the start for the mirrors. Without any mirror, as with a GMC profile, the read fails with `ENODEV` after the
  teardown and there is nothing left to read again.
- **Also unlike stock:** stock samples `put` once and trusts the copy (`libosExtractLogs`); the mirror reads
  `put` again after copying and counts slots GSP-RM may have lapped meanwhile as lost (`log_intact_from`). It starts
  over when GSP-RM booted again: `put` went back, or the last qword copied before is another one now. A new log
  that has already lapped that qword at the first look cannot be told from the old one going on, and neither can one
  that shows in the same drain whose second read of `put` fails. The mirror then keeps what is left of the old log below
  the new one, and the old loss count.
- **Suspect it when:** GSP log records are missing (mirror wrapped, or no mirror) around a failure, or the log of a
  failure is gone after a boot attempt that failed as well.
- **Code:** `src/nvidia/kernel/ga10x_gsp.rs` (`LOG_MIRROR_RINGS`).
- **Status:** open.

### SD-4852: an unbind can leave the last page of a memory mapper's bind that begins inside a page of its memory

- **Stock:** the record of a bind (class `0xfe`) holds the size that was asked for (`rs_server.c`, `serverInterMap`), so
  an unbind of that size ends all of it.
- **nvdriver:** the record holds the pages that were mapped. When the offset into the memory is no multiple of 4 KiB,
  that is one page more than the size, and an unbind of the size leaves this page mapped and its memory held, until the
  memory or the virtual object is freed or the page is unbound. A bind right behind the first is then refused with
  `NV_ERR_INVALID_ARGUMENT`.
- **Why:** the record tells which page table entries exist, and eviction writes them again from it.
- **Stock's likely reason:** guess: the size identifies the mapping when it is unmapped.
- **Suspect it when:** a client that binds at unaligned memory offsets cannot bind the next range, or its memory is not
  released after the unbind. Vulkan is not such a client: its sparse binds are aligned to 64 KiB.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`exec_mm_map`, comment `stock divergence SD-4852`),
  `src/nvidia/src/rmapi/gpu.rs` (`cut_binds`).
- **Status:** open.

### SD-1173v: the VBIOS read from the PROM refuses three layouts that stock does not check

- **Stock:** `kgspExtractVbiosFromRom_TU102` (580.178.04 `kernel_gsp_vbios_tu102.c`, `_nv041266rm`) finds the length
  of the PROM image chain with `s_locateExpansionRoms` and copies that many bytes from the first image. Three inputs
  are not checked. A non-last image of length 0 keeps the walk on the same image for ever. A chain of length 0, and a
  chain that begins at the offset an IFR header names and ends past the 1 MiB PROM window, are copied as they are.
  The ROM directory of an IFR version 3 header is taken at the flash status offset plus 4096, a 32-bit sum that can
  wrap (`s_romImgFindPciHeader_TU102`).
- **nvdriver:** `vbios_extent` ends the walk at the zero-length image (`NonProgressing`). `VbiosExtent::copy_range`
  refuses an empty range, a range that is not whole PROM words and a range that ends past the window. The IFR decode,
  shared with `_nv059939rm` (`rom_descriptors::lookup_base`), refuses a directory offset that does not fit 32 bits,
  reported here as `NV_ERR_INVALID_OFFSET`. In each case the GSP-RM boot fails before FWSEC is searched.
- **Why:** a first open that never returns, a read of the registers behind the PROM window and a directory found
  through a wrapped offset are each worse than a boot that fails with its reason in the log.
- **Stock's likely reason:** guess: no shipped PROM has one of these layouts.
- **Suspect it when:** a GPU that boots GSP-RM through FWSEC (Turing to Ada) fails its first open with
  `VBIOS: PROM image chain refused` or `VBIOS: PROM image chain outside the window` where stock boots or hangs.
- **Code:** `src/nvidia/src/gpu/ga10x_gsp.rs` (`vbios_extent`, `VbiosExtent::copy_range`, comment `stock divergence
  SD-1173v`), `src/nvidia/kernel/ga10x_gsp.rs` (`vbios_copy`).
- **Status:** open.

## PCIe

### SD-63 — a failed PEX lane-counter read returns its error instead of OK

- **Stock**: 580.178.04 `nv-kernel.o_binary` `_nv057450rm` (`0x6272d10`) returns `0x56` without `OBJBIF`, and
  otherwise `_nv017526rm` (`0x6278700`, bound at `OBJBIF+0x418` on all 12 tags GM107..GV100) reads `0x8d400`,
  `0x8d40c`, `0x8d410`, `0x8d414` and `0x8d418` through `_nv053907rm` and returns 0 whatever those reads did.
  `_nv053907rm` hands back a value, not a status: a missing register object gives the value `0xd0d0d0d0`
  (`_nv015884rm`), and a failed access leaves the value word it returns.
- **nvdriver**: `pex_lane_counters` stops at the first failed checked BAR0 read (`nv_rs_pci_read32` answers
  `-ENODEV` for a removed GPU) and returns that status; the parameter block keeps the caller's bytes.
- **Why**: the checked read tells "the GPU is gone" apart from a counter value, and the value stock's helper
  stores for the same failure is not established. Returning OK would report a reading that was never taken.
- **Stock's likely reason**: Guess: stock's register accessor reports a failure by logging and returning a
  value, so the control has no error to pass on.
- **Suspect it when**: `nvidia-smi pci --getErrorCounters` reports an error for the lane error field (RM
  `0x40` INVALID_STATE) on a GPU being removed, where stock would print counters.
- **Code**: `src/nvidia/src/rmapi/providers/bif.rs` (`pex_lane_counters`, comment `stock divergence SD-63`).
- **Status**: Open.

### SD-3320 — The compact PEX link-speed helper omits the `_nv017105` XV_0 force/restore and `gpu_4de5` write

- **Stock**: 580.178.04 `_nv017105` link-speed sequence forces and restores the `NV_XVE_PRIV_XV_0` bits 7/8 controls around the link change and writes `0x137450 = 3` when `gpu_4de5` is present.
- **nvdriver**: `PcieBifState::force_link_speed_with_pex` drives `NV_XVE_LINK_SPEED_CONTROL` bit 2 (hold) and the `NV_XVE_PEX_LINK_CONTROL` training protocol and defers control-word restoration after an error until PEX idle is confirmed, but omits the `NV_XVE_PRIV_XV_0` bits 7/8 force/restore and the `0x137450 = 3` write. Restoration is not a guarantee: a failed restore write returns its error and leaves bit 2 set. Temporary-control cleanup may still clear the hold; when the hold remains unresolved, the override records it in `PendingLegacyPcieRestore` (`pex_hold_written` / `pex_fallback`) and returns a cleanup-fatal `LegacyBifError`, so the next open confirms the PEX command is idle and retries clearing the hold before touching the link, while a hold cleared by that cleanup leaves no pending obligation and lets the attempt return note-only (no `cleanup_status`). When the failed attempt wrote no endpoint target (`hold_only`), deferred recovery still retrains toward the saved baseline but completes at the speed a finished retrain settles at, so later opens do not keep failing with `0x65`. On Pascal, the XP BIF override stage retries the same link-change command through this bounded helper (`NV_XVE_PEX_LINK_CONTROL` is an alias of `NV_XP_PL_LINK_CONFIG_0`, and `NV_XVE_LINK_SPEED_CONTROL` of `NV_XP_DL_MGR_0`) when the config-mirror retrain settles below the requested target; a completed shortfall is accepted as the observed generation instead of being rolled back, unless the link settled below the speed it started at, which is rolled back to that speed as a failed attempt (`0xffff`). Its entry poll of `NV_XVE_PEX_LINK_CONTROL` also fails closed: when the command field stays busy through the bounded poll budget, the helper returns `PEX_LINK_TRAIN_TIMEOUT` (`0x65`) before clearing the hold or programming the PEX command, leaving an inherited hold untouched for a later retry. The reconstructed stock phase-1 loop (`gv100_link.rs`) instead checks its timer before the read and breaks on timer expiry, proceeding to the link change even while the `NV_XP_PL_LINK_CONFIG_0` directive field is still non-idle. Its command-readback poll fails closed as well: when the programmed PEX command never reads back equal through the bounded poll budget, the helper returns `PEX_LINK_TRAIN_TIMEOUT` before issuing the trigger and starting training, whereas stock's reconstructed phase-2 loop checks its timer and breaks on timer expiry even when the `NV_XP_PL_LINK_CONFIG_0` readback still does not match the target, continuing into phase 3. Its completion poll fails closed too: after issuing a training trigger, if PEX remains busy until the shared completion budget expires, the helper returns `PEX_LINK_TRAIN_TIMEOUT` without rewriting the PEX speed field, whereas stock's reconstructed phase-3 path still samples LCS and rewrites the `NV_XP_PL_LINK_CONFIG_0` speed field on shortfall. Once training completes, the result status also differs: when the link settles below the requested target, the helper returns `Ok(observed)` with the achieved speed (after rewriting the PEX speed field to match), whereas stock's reconstructed helper returns `NvStatus(0xffff)` after recording the shortfall.
- **Why**: The XV_0 controls are already at the required setting on the target board and this compact helper has no BIF policy callbacks to restore them; `gpu_4de5` is absent on the path that calls it. Programming a new PEX command while the previous one is still busy would race the in-flight operation instead of timing it out cleanly, so the entry busy poll fails with a timeout before any link write. Triggering training on a command word that was never read back as accepted could act on an unprogrammed request, so the readback poll also times out before any trigger. Rewriting the PEX speed field while a triggered command is still busy could clobber the in-flight command and has no completed speed sample to decide the shortfall, so the completion poll times out before any rewrite. A completed training below the target is a real observed link state rather than a failed attempt: the override caller records `NOTE_LEGACY_PCIE_SHORTFALL` and continues at the achieved generation instead of treating startup as failed or retraining back down.
- **Stock's likely reason (guess)**: The full load-time `_nv017105` sequence owns BIF policy callbacks and the `pGPU->gpu_4de5` gate, while a standalone link override has neither. Its phase timer checks treat an expired budget as permission to proceed rather than as an error, and its fallback still writes the observed speed back before reporting a below-target result as `NvStatus(0xffff)`.
- **Suspect it when**: A link-speed override fails to train or leaves the link at the previous generation on a board whose XV_0 controls are not already set or whose `gpu_4de5` state differs; or an override returns `-EIO` (`-5`) with a cleanup note (`0x8100_0000 | status`) when cleanup could not complete — before programming PEX while an earlier PEX command is still busy, or after issuing a training trigger when PEX remained busy until the completion budget expired, where the full load-time sequence would proceed after its timer expiry; or a successful open records a note-only `NOTE_LEGACY_PCIE_GEN` with bit 31 set and timeout status `0x65` (`0x8000_0065`) when command readback timed out and rollback succeeded, where stock's reconstructed sequence would continue after its timer expiry; or startup continues below the requested generation with `NOTE_LEGACY_PCIE_SHORTFALL` after training completed below target, where stock's helper would return `NvStatus(0xffff)`.
- **Code**: `src/nvidia/src/gpu/pcie_bif.rs` (`force_link_speed_with_pex`, comment `stock divergence SD-3320`).
- **Status**: Open.

### SD-69: a PCIe counter that cannot be read is an error, not OK

- **Stock:** `_nv057449rm` (580.178.04, `0x20801813`) reads each requested counter through `_nv017519rm` and
  `_nv017518rm`. Their read helper returns a value and no status, so the control returns 0 for each defined counter.
  `_nv057451rm` (`0x20801819`, PCIe throughput) reads its counters through `_nv017531rm` in the same way.
- **nvdriver:** `pex_counters` stops at the first read that fails and returns its status. A PRI fault word (`0xbadXXXXX`
  or all ones) gives `NOT_SUPPORTED`, but not for the four lane counters, where all ones can be a count. The fields
  of the earlier mask bits keep their values. `pex_util_counters` has the same rule, and writes nothing after a failed
  read. A count with bit 31 set can look like a fault word: a throughput count during about 1 GB of traffic, and also
  a link state count (a stock V100 trace has `0xfc45c11e` in `0x88a50`). A removed GPU gives `INVALID_STATE` (`0x40`).
- **Why:** the low bits of a PRI fault word look like a count. No recorded reading shows which of these registers exist
  on each GM107 to GV100 chip.
- **Stock's likely reason:** guess: the register access of stock reports a fault in the log only.
- **Suspect it when:** `nvidia-smi -q` or an NVML client shows N/A for a PCIe error counter or the PCIe throughput where
  stock shows a number, or "Unknown Error" on a GPU that was removed.
- **Code:** `src/nvidia/src/rmapi/providers/bif.rs` (`pex_counters`, `pex_util_counters`).
- **Status:** open.

### SD-139: the PCIe throughput counters are started at activation, and are an error while they do not run

- **Stock:** its PMU firmware sets bit 0 of `0x88a44` when it gets a list of counters to sample: read, set the bit, write
  if the word changed. The images for GM107, GM20x, GP100, GP10x and GV100 have the same code. In a stock GM107 trace all
  seven counters are 0 while the bit is 0, and count in the later loads, where it is 1. `_nv017531rm` (`0x20801819`) does
  not look at the bit and answers OK with the counters as they are.
- **nvdriver:** never sends such a list, also where it runs this firmware (GV100). The activation of a GM107 to GV100
  GPU without GSP-RM sets the bit in the same way. `0x20801819` gives `NOT_SUPPORTED` and writes nothing while the bit
  is 0 (a failed read: SD-69).
- **Why:** a counter that does not run is no measurement of 0 KB/s.
- **Stock's likely reason:** guess: its firmware always has the counters running when a client asks.
- **Suspect it when:** `nvidia-smi -q` shows N/A for the PCIe throughput, or a trace of nvdriver shows a write to
  `0x88a44` that stock's CPU code does not do.
- **Code:** `src/nvidia/src/rmapi/providers/bif.rs` (`start_pex_util_counters`, `pex_util_counters`) and its two callers
  in `src/nvidia/kernel/rmapi_engine.rs`.
- **Status:** open. The write was not run on a card.

### SD-4994: PCIe AtomicOp requester is enabled during PCI open rather than gated on a peer-atomics request

- **Stock:** 620.73.04 `nvidia.ko` does not call `pci_enable_atomic_ops_to_root()` unconditionally on every PCIe
  device open; consumer PCIe P2P atomics are disabled by default.
- **nvdriver:** `nv_rs_pci_open()` calls `pci_enable_atomic_ops_to_root(pdev, PCI_EXP_DEVCAP2_ATOMIC_COMP32 | PCI_EXP_DEVCAP2_ATOMIC_COMP64)` on every PCIe GPU open (regardless of `force_p2p`), verifies endpoint 32/64-bit AtomicOp completer support in `PCI_EXP_DEVCAP2`, verifies intervening bridge `PCI_EXP_DEVCAP2_ATOMIC_ROUTE` and bridge/root-port `!PCI_EXP_DEVCTL2_ATOMIC_EGRESS_BLOCK`, records root-port `PCI_EXP_DEVCAP2_ATOMIC_ROUTE`, logs and continues on refusal (leaving `nv_rs_pci_atomic_ops_enabled(pci) == false` even if firmware left `DevCtl2.ATOMIC_REQ` set), and `rmapi_node.c` forwards those per-device results so peer PTE atomics and NVML `ATOMICS_SUPPORTED` stay disabled unless `force_p2p=0x211` is set, both peers passed `nv_rs_pci_open()`, and cross-root-port pairs also advertise `PCI_EXP_DEVCAP2_ATOMIC_ROUTE` on both root ports.
- **Why:** enabling the requester at PCI probe lets `force_p2p=0x211` use real hardware PCIe AtomicOps on capable root ports while keeping ordinary PCI open successful and keeping atomics off on incapable slots (such as a chipset-attached GPU).
- **Stock's likely reason:** guess: stock validates AtomicOp topology through its own platform whitelist / RM P2P initialization rather than unconditionally setting `DevCtl2.ATOMIC_REQ` at probe.
- **Suspect it when:** a PCIe GPU on an AtomicOp-capable root port has `DevCtl2.ATOMIC_REQ` set after `nvidia_rs` probe even with default `force_p2p=0x11`, or a device/switch quirk misbehaves when `ATOMIC_REQ` is enabled despite no peer atomic traffic.
- **Code:** `kernel-open/nvidia/pci_adapter.c` (`nv_rs_pci_open`, `nv_rs_pci_atomic_ops_enabled`, `nv_rs_pci_atomic_ops_root_route`, comment `stock divergence SD-4994`), `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_node_gpu_add_owned`), `src/nvidia/src/rmapi/system.rs` (`pcie_p2p_atomics_allowed_pair`).
- **Status:** open.

## NVLink

### SD-5180: GV100 runtime GPC MMU mirroring checks the GR reset bit

- **Stock:** `_nv044684rm` calls `_nv033291rm`, which writes the two FBHUB words if the GPC broadcast
  aperture resolves. The separate `_nv058089rm` caller can set `0x100c14` bit 17 for sysmem NVLink or the
  NISOHUB flag. `_nv047173rm` reads `RMNvLinkNisohub` into that flag and `RMNvLinkUsePeer` into a
  different field.
- **nvdriver:** `sync_gpc_mmu_num_active_ltcs` checks `NV_PMC_ENABLE` before writing the broadcast
  registers. The GPU-peer path updates neither the NISOHUB state nor `0x100c14`.
- **Why:** the runtime uses BAR0 directly and the GR load sequence mirrors FBHUB at initialization.
- **Stock's likely reason:** Guess: the graphics object resolves the active register aperture for its callers.
- **Suspect it when:** the GPC mirrors wait until GR loads.
- **Code:** `src/nvidia/src/gpu/nvlink_gv100.rs` (`sync_gpc_mmu_num_active_ltcs`).
- **Status:** open.

### SD-154: reading or clearing the error counters of a GV100 link that is not active, or that cannot be read, is an error

- **Stock:** `_nv047333rm` (580.178.04, `0x20803050`) reads the counters of each link that the discovery table of the
  GPU lists, also when the link is not active. The register reads give no status, so a register that does not answer
  becomes a count. `_nv038425rm` (`0x20803051`) clears them in the same way: it sets bits in the control registers of
  the link and writes back what it read, also a fault word. In other registers it clears throughput counters (bits 1
  and 3) and sets a bit for bit 21. Bits 0 and 2 give `INVALID_ARGUMENT`.
- **nvdriver:** `counters_gv100` answers `NOT_SUPPORTED` for a link that nvdriver has not brought up. A PRI fault word
  (`0xbadXXXXX` or all ones) also gives `NOT_SUPPORTED` if the link state register of that link gives one too; if not,
  the word is taken as a count. A fault word for the lane order (`0x3000`), which is not a count, always gives
  `NOT_SUPPORTED`. It writes no counts with an error. `clear_counters_gv100` gives `NOT_SUPPORTED`, and clears nothing,
  for the same links and for bits 0 to 3 and 21. It also gives `NOT_SUPPORTED` when a control register reads as a fault
  word. It does not write that register, but the registers and links before it are already cleared.
- **Why:** a count that was not read must not look like a count, and a counter that was not cleared must not look
  cleared. NVML asks only for links that `0x20803002` gives as active, and only for bits 8 to 17 and 20.
- **Stock's likely reason:** guess: it starts all links itself, and its register access reports a fault in the log only.
- **Suspect it when:** `nvidia-smi nvlink -e` shows an error for a link where stock shows a number.
- **Code:** `src/nvidia/src/rmapi/providers/nvlink.rs` (`counters_gv100`,
  `link_counters`, `clear_counters_gv100`).
- **Status:** open.

### SD-199: a GV100 that is alone gets no NVLink PLL or PHY start

- **Stock:** seen on one Quadro GV100 without a bridge (580.178.04, 2026-12-25; two runs with the default settings,
  one with `NVreg_NvLinkDisable=1`). Its first power input takes about 10 W more from a certain moment on, which does
  not come with NVLink disabled. That moment is not the open of the board: in one default run the input stayed at
  13.5 W for 10 s (1132 MHz, no load) and rose when a CUDA program started. In the other it rose to 23 W before any
  load, right after NVML had first been asked for the state of the links, among other things. The four links stayed in
  state 0. The probable cause is that stock powers link hardware of a board without a partner, on some request. That
  is a conclusion from these readings. Which request, and where in the driver, was not read.
- **nvdriver:** with `nvlink=1` (the default) a GV100 boots MINION, the link microcontroller, if its firmware is
  there, and sets up the clock words and resets of its links. The commands that start the link PLLs and the PHYs
  (`INITRXTERM`, `INITPLL`, `INITPHY`), the calibration and the training are sent only once two GV100s are running
  with MINION booted, and then to the links of both, bridged or not. Bridged links are then trained and used. A GV100
  that is alone does not get these commands.
- **Why:** a link needs a partner, and nvdriver looks for one only among the GPUs it runs itself. On a board that is
  alone the power would buy nothing. Under a load that stock held at 238 W with and without NVLink, stock without it
  ran the cores about 1% faster (1322 against 1304 MHz).
- **Stock's likely reason:** guess: its NVLink library brings the links up as far as they get before it knows
  whether anything is connected.
- **Suspect it when:** (expected from the above, not measured on nvdriver) after a CUDA program has started (perhaps
  also after an NVML query), a single GV100 draws 8 to 10 W less than on stock at the same clocks (before that, stock
  draws no more either); the split between its power inputs differs from stock's; its power rises when a second GV100
  is opened.
- **Code:** `src/nvidia/kernel/rmapi_engine.rs` (`set_nvlink_ready_and_train`, comment `stock divergence SD-199`).
- **Status:** open. Not measured: nvdriver's power beside stock's at the same clocks, nvdriver's power with two GV100s
  open, and a V100 PCIe or SXM2 on stock.

### SD-235: GV100 NVLink queries read direct bridge sense inputs and the VBIOS disable mask

- **Stock:** `_nv047699rm` (`0x7dbba5`) removes both VBIOS and registry masks from the discovered links. `_nv030091rm` (`0x9e7ff1`) selects the GPIO backend. A failed sense read stops the sweep with earlier results intact. The `0xcd` input applies separately, then `0xc3` and `0xc4` apply to the enabled mask together (`_nv041969rm` and `_nv041968rm`).
- **nvdriver:** no registry strip mask. A bridge sense pin with a nonzero input mux is treated as a failed read. Direct input reads use bit 14, including for a successful all-ones word. A failed read or PRI fault during GPIO lookup or sampling stops the sweep before committing the current group. An absent pin still permits the group to commit. Unreadable discovery returns zeroed capabilities and masks. Untrained links report RX and TX as unknown without reading the DLPL status registers.
- **Why:** the other GPIO input backends and the stock registry override are not implemented for these queries. Stock reads the RX/TX registers even when a link is disconnected (`_nv038102rm`).
- **Stock's likely reason:** guess: other board layouts and administrator overrides can change which links should be enabled.
- **Suspect it when:** a bridge plugged into a board with a non-direct sense input, or a link disabled by a stock registry setting, gives a different NVLink capability.
- **Code:** `read_gv100_nvlink_caps` in `src/nvidia/src/rmapi/nvml_ctrl.rs`; `encode_status_gv100_with_pci` in `src/nvidia/src/gpu/nvlink.rs`.
- **Status:** open.

### SD-300: `ga10x_nvlink=probe` asks GSP-RM about NVLink without KernelNvlink's StateLoad

- **Stock:** CPU-RM sends the four read-only internal controls as parts of KernelNvlink, on GSP-RM's internal client
  (`knvlinkExecGspRmRpc`, `kernel_nvlink.c` 580.178.04 :2635). `GET_NVLINK_DEVICE_INFO` (`0x20800a87`) and
  `GET_IOCTRL_DEVICE_INFO` (`0x20800a8e`) at construction (`knvlinkIsPresent_IMPL`, `kernel_nvlinkstate.c` :257-279);
  `ARE_LINKS_TRAINED` (`0x20800a90`) for the links its StateLoad enabled, after SYNC, ENABLE_LINKS and the bridge
  filter (`knvlinkDetectNvswitchProxy_IMPL`, `kernel_nvlink.c` :1360-1380); `GET_LINK_AND_CLOCK_INFO`
  (`0x20800a93`) only from `GET_NVLINK_STATUS`, for the enabled links and after its own core-library discovery,
  which can itself bring links to SAFE (`common_nvlinkapi.c` :863-934).
- **nvdriver:** the GA10x path has no KernelNvlink and sends no NVLink control at all (the default). With
  `ga10x_nvlink=probe` it sends the four once after GSP-RM is up, `0x20800a90` and `0x20800a93` for every link
  `0x20800a87` discovered (580 layout: `0x20800a90` for the links below 32, as stock's `KNVLINK_GET_MASK(..., 32)`),
  with nothing before them, logs the answers and keeps nothing. A failed discovery (`0x20800a87` or any
  `0x20800a8e`) ends it, as stock then treats KernelNvlink as absent; a refused `0x20800a90` or `0x20800a93` is
  logged and the next query is still sent.
- **Why:** to see what GSP-RM reports on a GSP-route GPU when the CPU side has sent it nothing, before any of the
  StateLoad, training and peer setup steps are written. The probe needs only controls whose stock use is a query.
- **Stock's likely reason:** guess: stock asks for the state of links it has set up itself, and has no use for a view
  before that.
- **Suspect it when:** a GPU booted with `ga10x_nvlink=probe` logs an Xid, a GSP-RM error or a transport error right
  after the `nvlink probe:` lines (the GSP-RM handlers are closed; that they only read is inferred from their stock
  use and their headers, not read from the firmware), or a link's state differs between two boots with and without
  the probe.
- **Code:** `src/nvidia/src/gpu/nvlink_gsp.rs` (`run_probe`, comment `stock divergence SD-300`),
  `src/nvidia/kernel/ga10x.rs` (`nvlink_probe`).
- **Status:** open (opt-in, default off). Not run on hardware.

### SD-301: `ga10x_nvlink=status` answers NVLink CAPS and STATUS from discovery alone

- **Stock:** CPU-RM answers `NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS` (`0x20803001`) and `_GET_NVLINK_STATUS`
  (`0x20803002`) itself, from KernelNvlink (`common_nvlinkapi.c` 580.178.04 :234-347 and :726-985, 620.85.02 :739-998;
  flags 0x10118 and 0x10108, no ROUTE_TO_PHYSICAL). KernelNvlink exists when GSP-RM answers `GET_NVLINK_DEVICE_INFO`
  and every IOCTRL's `GET_IOCTRL_DEVICE_INFO` (`knvlinkIsPresent_IMPL`, `kernel_nvlinkstate.c` :257-279). Its StateLoad
  (:347-560) then SYNCs link masks and VBIOS info with GSP-RM (`0x20803039`) and removes the links the VBIOS, the
  registry or a hypervisor disabled (`_knvlinkFilterDiscoveredLinks`, :76-104), enables the rest (:511-515), and finds
  the bridged links through the core library (`knvlinkFilterBridgeLinks_TU102`). STATUS runs the core library's link
  discovery for the enabled links before it asks GSP-RM `GET_LINK_AND_CLOCK_INFO` (`0x20800a93`, :863-934), and fills
  each link's far end from what the core library found.
- **nvdriver:** with `ga10x_nvlink=status`, on GA102-GA107, the boot sends only the two discovery controls and keeps
  what stock's StateLoad would leave when no link is VBIOS- or registry-disabled: enabled = discovered, bridge-sensable
  = discovered, no bridged link, L2 off (Linux). CAPS is answered from that without GSP-RM; STATUS sends one
  `0x20800a93` for the enabled links and reports no far end (not connected, remote link 0xff, remote type NONE). On
  580 GSP-RM, whose answer has no `nvlpwIdx`/`enabledNvlpwMask`, a 595/620 caller gets each link's index and the
  enabled links (what stock 620 answered on an RTX 3090 [O]). Without `status`, or when discovery fails, both controls
  go to GSP-RM as before, which answers every mask zero.
- **Why:** NVML and `nvidia-smi nvlink` read CAPS bit SUPPORTED and STATUS; GSP-RM's zero answers make them report "Device
  does not have or support Nvlink" where stock reports four inactive links. The SYNC control writes GSP-RM state and
  belongs to the StateLoad and training work that is not written yet.
- **Stock's likely reason:** the SYNC carries the VBIOS and hypervisor link disables to the CPU side; the core-library
  discovery is what finds a bridge's far end.
- **Suspect it when:** a GA102 board without NVLink fingers (RTX 3080, 3080 Ti) or a VM with links disabled by the
  hypervisor shows NVLink links with `status` that stock does not show; a GPU with a bridge reports its links not
  connected or INIT where stock reports SAFE or ACTIVE with a far end; or CUDA peer setup on such a GPU differs.
- **Code:** `src/nvidia/src/gpu/nvlink_gsp_ctrl.rs` (`discover`, `encode_caps`, `encode_status`),
  `src/nvidia/kernel/ga10x.rs` (`nvlink_discover`, `nvlink_status`), `src/nvidia/kernel/gsp_route.rs` (the
  `0x20803001`/`0x20803002` arms), comments `stock divergence SD-301`.
- **Status:** open (opt-in, default off). Not run on hardware.

## Channel preemption

### SD-3343: GV100 serves only some software methods of the graphics classes, without waiting for the engine

- **Stock:** 580.178.04 `_nv031677rm` picks a method by class and number. Before the handler it waits for an idle
  graphics engine (`_nv033728rm`). It writes back a register word that it could not read, takes any data word, and
  serves compute (C3C0) `0x1528` like 3D. With bit 31 of the trapped address set, `_nv032696rm` can take another
  subchannel from `0x400208`. For a pair that stock does not serve, it logs Xid 11 and starts the recovery of the
  channel (run offline up to the call of `_nv053789rm`; the stop inside it was read, not run). It serves an exception
  of the same interrupt before the method (run offline).
- **nvdriver:** it serves 3D `0x10bc`, `0x10c8`, `0x10b0`, `0x1528` and compute `0x0238`, `0x023c`, `0x0250`, and it
  does not wait. For the 3D methods and `0x0238` it writes nothing when bit 31 is set, or when the chip, class or data
  word reads as `0xffffffff` or `0xbad.....`. `0x023c` and `0x0250` are also served for another class. Every other pair
  is acknowledged and does nothing: no Xid, and the channel goes on. It serves the method before an exception.
- **`0x1528` with data 1:** stock writes all ones to the warp and to the global report mask. nvdriver writes
  `0x04c5eb76` to the warp mask: the start value `0x04c1eb72` and the bits of the warp codes `0x02` and `0x12` (nvgpu,
  `hw_gr_gv100.h`). Of the codes that all ones would add, only for these does stock stop the channel on a single error
  (all codes to `0x21`, run offline), and nvdriver stops it for every warp code. For `0x18` ("TEX FORMAT Errors") and
  `0x19` ("TEX LAYOUT Errors") stock logs Xid 13 and goes on; nvdriver is not expected to get them. That bit n reports
  code n for a code without a named bit, such as these two, is an inference.
- **Why:** the four 3D methods are the ones that stock's libraries send by default or in their Vulkan state. The compute
  ones are a twin of `0x10bc` and two that were served before. A wait in the interrupt has no measured limit.
- **Stock's likely reason:** guess: earlier work of the program must not see the new setting.
- **Suspect it when:** a draw just before one of these methods behaves as with the new setting; a program's setting has
  no effect; stock logs Xid 13 for a texture format or layout error and nvdriver does not; or an expected Xid 13 is
  missing next to a `0x1528` with data 0, which clears the report masks first.
- **Code:** `src/nvidia/src/gpu/gv100_irq_service.rs` (`serve_gv100_sw_method`, comment `stock divergence SD-3343`).
- **Status:** open.

### SD-96: a GV100 group preempt waits 100 ms by default, not 4 s

- **Stock**: `_nv028339rm` waits for the group to leave its engines for up to 4 s (`OBJGPU+0x1e0c`). In each iteration
  it services the pending interrupts (`_nv037739rm`).
- **nvdriver**: waits 100 ms (`PREEMPT_LIMIT_US`) when the client gives no timeout, and only reads status registers.
- **Why**: the wait holds the RM node lock. That lock also holds off the fault and recovery workers, so a hung group
  must reach the caller's recovery soon. A teardown waits one or more times for each channel, and the total has to stay
  under the hardware context-switch timeout (register `0x2a0c`, 4.19 s).
- **Stock's likely reason**: Guess: 4 s is the general GPU timeout, and stock can wait that long because it services
  interrupts in the wait.
- **Suspect it when**: a shader or compute kernel that runs longer than 100 ms is on the GPU, and `0xa06c0105`
  (`NVA06C_CTRL_CMD_PREEMPT`) or the destroy of a UVM copy-engine channel returns `TIMEOUT` (0x65). `EVICT_CTX` returns OK
  after a timeout and leaves its target channel disabled: the sign is a channel that no longer runs. A channel free
  returns nothing: the sign is an engine recovery that stops the work of another channel
  of the group, or GPU memory of the freed channel that stays in use until the next schedule on its runlist.
- **Code**: `src/nvidia/kernel/rmapi_engine.rs` (`PREEMPT_LIMIT_US`).
- **Status**: Open.

### SD-5145: Pascal compute preemption requests for CILP fall back to CTA by default

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`[A]`): `_nv006052rm` maps GP100 to chip index `0x1d`; `_nv005887rm`
  installs the `0x20801210` body `_nv033514rm` at `+0xdf8` and `_nv033715rm` at `+0xe08`. `_nv033715rm` writes the
  requested compute mode to MAIN `+0x84` (`0x66d79a`/`0x66d7a1`) and accepts modes up to 2 (CILP).
- **nvdriver**: the `0x20801210` handler `set_gp107_compute_preemption` is not wired in production: production
  engines do not override `uses_pascal_runtime_ramfc`, so the control takes the legacy stub and returns OK for a
  compute mode up to 2 (`INVALID_ARGUMENT` above) without invoking `set_gp107_compute_preemption`. The `gp100_cilp`
  parameter and production opt-in wiring are deferred. When the handler does run, it maps a CILP (2) request to CTA
  (1) (`RMFailOnNoCILP=0`) unless `gp100_cilp` is on, the GPU is a GP100, and the signed Pascal graphics owner is
  active (`pascal_cilp::cilp_allowed`, default off). With a MAIN image it stores and writes the effective CTA mode
  and returns OK; without a MAIN image it only stages the mode in the TSG and does not write MAIN.
- **Why**: PR #332 saw FECS wedge in CILP save on GP102 when two concurrent CUDA processes timesliced on GR0
  mid-kernel; CTA lets FECS drain executing thread blocks before saving MAIN. CILP stays opt-in for GP100 until that
  save path is verified.
- **Stock's likely reason**: Guess: GP10x supports CILP and userspace requests it; the public gp10b path writes CILP
  (2) to MAIN `0x84` alone.
- **Suspect it when**: A CUDA program asks for compute mode CILP (2) and the request returns OK without changing
  compute preemption (the legacy stub answered and `0x20801210` never reached `set_gp107_compute_preemption`);
  once the handler is wired, when the request gets CTA (long kernels pause only between thread blocks), or a CILP
  save wedges FECS with `FECS_CTXSW_STATUS_1=0x342` and `SM_PREEMPT_CTL=0x20` while two CUDA processes timeslice on
  GR0 mid-kernel.
- **Code**: `src/nvidia/src/rmapi/channel.rs` (`set_gp107_compute_preemption`, `Engine::uses_pascal_runtime_ramfc`,
  `Engine::gp100_cilp`, comment `stock divergence SD-5145`), `src/nvidia/src/rmapi/gpu.rs` (`0x20801210` dispatch),
  `src/nvidia/src/gpu/pascal_cilp.rs` (`requested_compute_mode`, `main_compute_mode`, `cilp_allowed`).
- **Status**: Open. Handler and helpers are unwired in production; `gp100_cilp` defaults off and its parameter and
  production opt-in wiring are deferred.

## Timer

### SD-5220: Non-GPL adapter fallbacks for pre-6.9 primary-GPU detection, jiffy-backed nano timers, and coarse monotonic clock

- **Stock:** OGKM 580.178.04 (`kernel-open/nvidia/nv.c`, `kernel-open/nvidia/os-interface.c`, `kernel-open/nvidia/nv-nano-timer.c`) declares `MODULE_LICENSE("Dual MIT/GPL")` and calls `EXPORT_SYMBOL_GPL` helpers `vga_default_device()`, `hrtimer_*`, and `ktime_get_ns()`.
- **nvdriver:** Under `KBUILD_MODNAME`, `ga10x_adapter.c` falls back to `nv_rs_pci_is_boot_vga()` (`IORESOURCE_ROM_SHADOW`) on pre-6.9 kernels without `video_is_primary_device()`, `nano_timer_adapter.c` uses `mod_timer()` with `u32`-clamped microsecond-to-jiffy conversion, and `clock_adapter.c` uses `EXPORT_SYMBOL` `ktime_get_coarse_ts64()` (`CLOCK_MONOTONIC`).
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so these 8 core adapter objects import zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux exports `vga_default_device`, `hrtimer_*`, and `ktime_get_ns` as `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Suspect it when:** A pre-6.9 non-x86 board reports `bIsPrimary == 0` when VGA arbiter selected the GPU without `IORESOURCE_ROM_SHADOW`, or a sub-jiffy nano timer / sub-tick monotonic poll rounds to tick granularity.
- **Code:** `kernel-open/nvidia/ga10x_adapter.c`, `kernel-open/nvidia/nano_timer_adapter.c`, `kernel-open/nvidia/clock_adapter.c`, `kernel-open/nvidia/nv_rs_nongpl.h` (`stock divergence SD-5220`).
- **Status:** open.

### SD-71: a GPU time that cannot be read is an error, except in the time correlation

- **Stock:** `subdeviceCtrlCmdTimerGetTime_IMPL` (580.178.04 `subdevice_ctrl_timer_kernel.c`, `0x20800403`) ignores the
  status of `tmrGetCurrentTime` and returns OK. The time is then ~0 for a lost GPU or a GPU in reset. When TIME_0 has
  bad low bits three times, `tmrGetTimeEx_GM107` starts PTIMER again and the time is 0. The time correlation
  (`0x20800406`, `_nv058659rm`) checks the GPU only for the OS time: a GPU that is lost gives `GPU_IS_LOST`. For the
  TSC and the platform time it uses the register words as they are, so a lost GPU gives OK and a time of ~0.
- **nvdriver:** the control returns `GPU_IS_LOST` for a failed read, and `INVALID_STATE` for bad TIME_0 bits or a high
  word that does not settle in eight tries. A pre-GSP GPU without an active engine has no PTIMER access and gets
  `NOT_SUPPORTED`. The time is ~0 in each case. PTIMER is not started again. This applies to a pre-GSP GPU and to the
  default GSP path (`gsp_route.rs`). The older session path (`gsp_bringup::forward_escape`, for example with
  `ga10x_gsp=0`) sends the control to GSP-RM.
  On a pre-GSP GPU, `0x20800406` returns OK with paired CPU and GPU times. Clocks 1 and 2 take the requested number
  of samples. With a count of 0 they read neither clock and return OK even if the GPU is lost. Clock 3 takes one
  sample for any valid count, including 0. If the CPU clock is unavailable, the engine is inactive, the GPU is lost
  or its timer cannot provide a stable value, the driver writes `(0, 0)` for that sample and continues.
- **Registers of `0x20800406`, stock:** for clocks 2 and 3 (`_nv059580rm` and
  `subdeviceCtrlCmdTimerGetGpuCpuTimeCorrelationInfo_IMPL`) stock reads the high word once, then only the low word
  between two CPU times, and the high word again after the third sample. If it changed, all three are taken again. On
  GV100 stock reads `NV_USERMODE_TIME_0` and `_1` (`0x810080`, `0x810084`) for these clocks while
  `PDB_PROP_GPU_NV_USERMODE_ENABLED` is set (`tmrGetGpuPtimerOffset_GV100`, `_nv059609rm`, `_nv059606rm`), and
  `0x9400` and `0x9410` while it is not.
- **Registers of `0x20800406`, nvdriver:** each GPU time is one checked read of high, low and high word, so at least
  three registers lie between two CPU times. GV100 always uses `0x9400` and `0x9410`. The CPU time is the start plus
  half of the gap; stock halves the sum of both times, which is the same as long as the sum fits in 64 bits.
- **Why:** a caller cannot tell ~0 or 0 with OK from a time. `0x20800406` is the exception, also for a lost GPU and a
  timer that gives no clean value: NVML sends it with the OS time when it sets up a GPU (580.178.04 `libnvidia-ml.so`,
  `cDmalDeviceInit`, 0xa2430, disassembly), and the first versions of `nvmlInit` (0x93c00), `nvmlDeviceGetCount`
  (0x93f70) and `nvmlDeviceGetHandleByIndex` (0x941e0) stop at the first GPU whose setup fails, except for missing
  permission. An error would hide the healthy GPUs after it. Stock can do that for a lost GPU, but nvdriver also reads
  a PRI error word in TIME_1 as a lost GPU, which stock does not. The registers: `0x20800406` uses the read that
  `0x20800403` has, with its checks, and stock reads the same two registers on GV100 without the property.
- **Stock's likely reason:** guess: the wrapper has always returned OK, and its callers do not check the time. For the
  registers also a guess: one register between two CPU times keeps the gap short, and the usermode page is the
  timer that user space reads on GV100.
- **Suspect it when:** a program that asks for the GPU time gets RM status `0xf` or `0x40`, or `0x56` on a pre-GSP GPU
  that is not active; or `0x20800406` returns OK with a CPU and GPU time of 0, also for a GPU that is lost.
  The registers: converted GPU times for clocks 2 and 3 are less exact than on stock by about two
  register reads, or a GV100 gives times that do not agree with its usermode timer.
- **Code:** `src/nvidia/src/rmapi/providers/tmr.rs`, `src/nvidia/src/rmapi/gpu.rs`, `src/nvidia/kernel/gsp_route.rs`.
- **Status:** open.

### SD-72: TIMER_SCHEDULE is refused

- **Stock:** `subdeviceCtrlCmdTimerSchedule_IMPL` (580.178.04 `subdevice_ctrl_timer_kernel.c`, `0x20800401`) runs in
  CPU-RM, also on a GSP GPU (flags `0x8`, no `ROUTE_TO_PHYSICAL`). It starts an OS timer that calls the client's
  `NV2080_NOTIFIERS_TIMER` event one time. Without a kernel callback event on the subdevice, or when a timer is already
  scheduled, it returns `INVALID_STATE`.
- **nvdriver:** the control returns `NOT_SUPPORTED` and does not change the parameters. The default GSP path
  (`gsp_route.rs`) does not send it to GSP-RM. The older session path (`gsp_bringup::forward_escape`, for example with
  `ga10x_gsp=0`) does.
- **Why:** nvdriver has no timer that notifies this event. An OK would report a callback that never comes.
- **Stock's likely reason:** none needed; stock implements the control.
- **Suspect it when:** a kernel client that schedules a subdevice timer gets RM status `0x56`, or waits for a
  `NV2080_NOTIFIERS_TIMER` event.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`0x2080_0401`), `src/nvidia/src/rmapi/ctrl_ext7.rs` (`CMD_SUBDEV_0401`).
- **Status:** open.

### SD-201: NVD_GET_TIMESTAMP has no TSC off x86

- **Stock:** `cliresCtrlCmdNvdGetTimestamp_IMPL` (620.85.02 `client_resource.c:4121-4165`, 580.178.04
  `client_resource.c:3528`, `0x603`) answers clock id TSC (2) with `portUtilExReadTimestampCounter`, which reads the
  architecture's counter on x86 (`rdtsc`), aarch64 (`cntvct_el0`), ppc64le and riscv64 (`util_gcc_clang.h:154-205`);
  only a build without one answers `NOT_SUPPORTED`.
- **nvdriver:** reads the clock through `Engine::cpu_clock`, whose kernel adapter (`nv_rs_os_cpu_clock`,
  `ga10x_adapter.c`) has a TSC only under `CONFIG_X86` (`rdtsc_ordered`). On another architecture clock id 2 answers
  `NOT_SUPPORTED` and leaves the buffer. Ids 0, 1 and 3 are the same as stock on every architecture.
- **Why:** the adapter is shared with the time correlation (`0x20800406`, clock 2), whose stock counterpart was only
  checked on x86; adding a counter there changes that control too.
- **Stock's likely reason:** not applicable (stock has a counter on each architecture it builds for).
- **Suspect it when:** a tool on an aarch64 host gets `0x56` from `0x603` with `cpuClkId` 2.
- **Code:** `src/nvidia/src/rmapi/client.rs` (`nvd_timestamp`, comment `stock divergence SD-201`),
  `kernel-open/nvidia/ga10x_adapter.c` (`nv_rs_os_cpu_clock`).
- **Status:** open.

## System sleep and teardown

### SD-39: system sleep waits at most 12 s for calls inside the driver, then refuses
- **Stock:** suspend takes `nv_system_pm_lock` for writing (`nv.c`, `nv_set_system_power_state`, 620.73.04) and waits
  for the tasks inside without a limit. Every file operation takes it for reading.
- **nvdriver:** the same, with one gate for the RM API and UVM files (`entry_gate.h`), but the wait ends after
  `NV_RS_GATE_DRAIN_MS` (12 s, just above one GSP RPC timeout). GPUs that suspend in parallel share these 12 s.
  The gate then opens again, which can take one RCU grace period more for each of them, and the suspend fails with
  `-EBUSY`, before anything on the GPU was touched. The gate closes in the device's suspend callback, not in the
  procfs interface nvidia-sleep.sh uses, which nvdriver does not have.
  Once this wait ran out for one GPU, every GPU that closes the gate later in the same attempt refuses too, before it
  is touched. Any other failure of a device that suspends in parallel does not stop them, as in stock.
  A pageable `UVM_MIGRATE` to a GPU, which moves a page at a time (SD-172), stops at its next page once the gate is
  closing (`nv_rs_gate_closing`), so it does not hold the closer for longer than one page.
  Opening the control or the UVM node does not wait: the control node is a misc device, and so is the UVM node unless
  it stands in for stock's `nvidia-uvm` (`uvm_sysfs_compat`). A sleeper would hold the kernel's `misc_mtx`, and these
  opens set up host memory only. The per-GPU node has its own major number, as stock's nodes do, and its open waits.
  Where no class device can be made for it (a default build without `-DNV_RS_GPL_CLASS_DEVICE=1`, SD-5243), the
  per-GPU node is a misc device too, and its open gets `-EAGAIN` while the gate is closed instead of waiting.
- **Why:** a GPU reset will close the same gate, and it must be able to give up when a call never returns.
- **Stock's likely reason:** Guess: its lock is an rwsem, which has no bounded write wait.
- **Suspect it when:** the machine does not go to sleep and dmesg shows `system sleep refused: a call into the driver
  did not finish`. The call that did not return is the fault to look for. `it was refused for another GPU` follows
  from that on machines with several GPUs.
- **Code:** `kernel-open/nvidia/entry_gate.c`, `kernel-open/nvidia/pci_driver.c` (`nv_rs_pm_system_suspend`).
- **Status:** open.

### SD-48: system sleep ends the programs' GPU work instead of saving it

- **Stock**: `gpuPowerManagementEnter` (580.178.04 `gpu_suspend.c`) unloads the state with `GPU_STATE_FLAGS_PRESERVING`
  and sends `UNLOADING_GUEST_DRIVER` with `bInPMTransition` 1. GSP-RM's state and the driver's own video memory are
  saved, and the channels exist again after the resume. The contents of ordinary client video memory are not kept by
  default in 580.178.04; 620.85.02 keeps them.
- **nvdriver**: a full teardown. Every program's channel gets `ROBUST_CHANNEL_PREEMPTIVE_REMOVAL` (45) in its error
  notifier and its listeners are woken, then GSP-RM's clients are freed, then GSP-RM is unloaded with `bInPMTransition`
  0. After the resume GSP-RM boots anew: OpenGL reports a guilty reset, CUDA returns an error, programs must start over.
  When such a program exits, UVM gives its memory back without an unmap or an `UNSET_PAGE_DIRECTORY`, which the new
  GSP-RM could not confirm (`SysmemPageTree::lost_and_stopped`); after a stop that was not confirmed it stays held.
- **Why**: only `sleep_save_vram` saves GSP-RM's state and the video memory, off by default and on few GPUs so far
  (SD-190).
- **Stock's likely reason**: users expect their programs to survive a sleep.
- **Suspect it when**: a program loses its GPU context or stops with Xid 45 in its notifiers after a system sleep.
- **Code**: `gsp_route::fail_channels`, `gsp_route::free_firmware_clients`, called by `Ga10xGpu::teardown`.
- **Status**: Open.

### SD-170: `s2idle_keep_gpu` leaves a GPU in use powered during suspend-to-idle

- **Stock**: with `EnableS0ixPowerManagement=1` the GPU enters GC6 in suspend-to-idle: video memory stays in self-refresh
  and the rest of the GPU is off (610.57.04 `RmGcxPowerManagement`). Otherwise the memory is copied to system memory.
- **nvdriver**: neither exists. By default a sleep ends the programs (SD-48). With `s2idle_keep_gpu=1` the GPU stays in D0
  with GSP-RM running, only if the system is on AC power when the sleep starts and a program has a GPU VA space in UVM.
  The kernel's `power_supply_is_system_supplied()` decides what AC power is: a desktop counts, but before Linux 6.4 not
  one with a wireless mouse or keyboard whose battery the kernel lists.
  Unplugging it during the sleep changes nothing: the GPU then runs on the battery until the system wakes. Hibernation,
  S3 and a sleep started on battery tear it down as before, unless `sleep_save_vram` saves it (SD-190). The entry gate
  (SD-39) is closed for this sleep too. At resume GSP-RM must still run, or the GPU is torn down.
  If the GPU does not answer at all then, its DMA cannot be confirmed stopped: it is quarantined, and a later resume does
  not bring it back, even if it answers again. That takes a reboot.
  `s2idle_keep_gpu=2` drops both conditions, for a desktop whose compositor uses the GPU, and refuses S3 (`EBUSY`
  from `.prepare`, before any device is suspended) while the GPU has a session to lose. Hibernation is not refused.
  For the sleep nvdriver takes the clock boosts of the programs back (`NV2080_CTRL_CMD_PERF_BOOST`: libcuda asks for one
  without an end and clears it about 15 s after the last work, which a frozen program cannot do) and asks for them again
  at resume. The sleep can end a boost with an end early: one for CUDA returns for about two seconds only, also if it
  had run out before, any other not at all. If a subdevice also holds a CUDA boost without an end, GSP-RM has one
  without an end for both, and both return as such. GSP-RM counts the CUDA boosts of all programs together: if one did
  not return, its program's own CLEAR would end another one's boost. At most 1,024 are taken back. One that GSP-RM
  refuses or does not answer about is lost, and the program's CLEAR for it is answered without GSP-RM; if GSP-RM still
  holds it, it stays until its subdevice is freed. Not taken back: a boost without the CUDA flag of a subdevice that
  asked for both kinds, which no CLEAR reaches.
- **Why**: suspend-to-idle does not cut the GPU's power, so its programs can go on without saving anything.
- **Stock's likely reason**: a guess: the power. An idle GPU in D0 draws several watts for the whole sleep.
- **Suspect it when**: the system draws more power or gets warm in suspend-to-idle on AC power, or a program runs at
  lower clocks after a sleep than before.
- **Code**: `kernel-open/nvidia/pci_driver.c` (`nv_rs_pm_stays_on`, `nv_rs_pmops_prepare`),
  `src/nvidia/kernel/gsp_route.rs` (`pause_perf_boosts`, `resume_perf_boosts`).
- **Status**: Open.

### SD-190: `sleep_save_vram` saves a GPU during a suspend only when it is set, with `1` only if a CUDA program uses it

- **Stock**: 580.178.04 always keeps the programs' objects in a suspend. What of their video memory is saved follows
  `NVreg_PreserveVideoMemoryAllocations` (`kernel-open/nvidia/nv-reg.h`); only allocated memory is copied
  (`memmgrSavePowerMgmtState_KERNEL` in `mem_mgr_pwr_mgmt.c`). `nv_preempt_user_channels` in `kernel-open/nvidia/nv.c`
  revokes the programs' mappings and stops their channels at once, without a wait for running kernels.
- **nvdriver**: by default a sleep ends the programs (SD-48). With `sleep_save_vram=1` (GB20x with the 580 GSP-RM, AD10x
  with the 615 one) the programs are paused, their video memory and all of the kernel side's area are copied to system
  memory, and GSP-RM saves itself. Free memory is left out, as in stock. The driver hands free memory out as zeroed, so
  it queues the zero of the free heap again after the sleep. The system memory is reserved before the programs are
  frozen, with room for 256 MiB that they allocate until then. When they allocate more, the sleep is refused with
  `EBUSY` before any device suspends; the next one has room for it. That holds also when `s2idle_keep_gpu=1` would
  leave the GPU on, as AC power can go before the GPU's turn. If any step fails the GPU is torn down as before. A
  hibernation does the same, whatever `s2idle_keep_gpu` says, so its image has the saved memory in it: it needs that
  much more swap space and time. One GPU at a time is saved, the first that gets the memory for it before the programs
  are frozen. The GPUs with a CUDA program come first there, so with `2` a desktop's GPU does not take the place of
  one that computes.
  With `1`, a GPU without a CUDA program is torn down as before, also when a graphics program uses it; with `2` it is
  saved whatever uses it. With either, a GPU is torn down while
  video memory is exported to another device as a dma-buf (RM exports; not the PRIME path of the DRM driver). A GPU
  with the replayable fault service (`uvm_r620_faults`) is not saved either: unless `s2idle_keep_gpu` keeps it powered, it
  is torn down. On resume or restore the driver opens the entry gate (SD-39) before user tasks run again.
  If hibernation stops after the snapshot, the saved GPU stays off until the post-hibernation notifier runs.
  User tasks can already be running then, so calls to other GPUs can wait at the same gate while the notifier
  tries to power on the saved GPU. After two failed attempts the driver gives up the programs' state and opens
  the gate. Calls find no such GPU and accesses to its BARs end with SIGBUS. The driver retries every 5 s and
  restarts the GPU when it powers on. Before the kernel
  freezes the programs it takes their BAR mappings away and waits up to 5 s until GR0 is quiet for 20 ms, so that no
  running kernel is interrupted, not even one that spins until its program's CPU side writes a flag. An access to such a
  mapping is tried again until the pause ends, as in stock (620.85.02 `nvidia_fault` in `nv-mmap.c`), but sleeps for 1 to
  2 ms before each try; stock keeps a CPU busy. The program goes on up to 2 ms after the pause ends.
  A restore that fails restarts the GPU without its programs. While an open of the diagnostic node holds the GPU
  that is refused, so it is tried again every 5 s and the programs stay blocked until then.
  A GPU whose context buffers have outgrown the kernel side's area, so that it borrows memory of the client heap
  (SD-102), is torn down instead of saved.
  A GPU that does not get quiet before the freeze, or is busy again after it, is torn down instead of saved. The page list of GSP-RM's own video memory
  has to fit four RPC records (about 127 MiB); a GPU with more is torn down too.
- **Stock's likely reason** (a guess): a sleep must never cost a program its state.
- **Why**: a program with a GPU VA space in UVM is what cannot start over by itself. A desktop session cannot either,
  but its save is less tested, so it is a value of its own.
- **Suspect it when**: a suspend fails or takes long with little free system memory, or a program computes wrong results
  after a sleep. A kernel of about 5 ms that the pause does interrupt never ends, with stock 580.196.07 neither.
- **Code**: `kernel-open/nvidia/pci_driver.c` (`nv_rs_pm_saved`), `src/nvidia/kernel/ga10x_scrub/sleep_copy.rs`.
- **Seen on hardware**: AD102 with the 615.71.09 GSP-RM, 2026-12-27, suspend to RAM for 20 s: a CUDA program with
  8.9 GiB of video memory, and (`2`) an X server with a GL program beside it went on with their data intact. The save
  takes 0.6 s and the restore 0.9 s. Hibernation was not run there.
- **Status**: Open.

### SD-311: Before FSP, GSP-RM that did not suspend is not saved

- **Stock:** 580.178.04 `kgspUnloadRm_IMPL` (`kernel_gsp.c`) goes on when `UNLOADING_GUEST_DRIVER` fails, and
  `kgspTeardown_TU102` ignores the result of its wait for the suspended core. Booter Unload gets the address of
  `GspFwSRMeta` in every case. 615.71.09 and 620.85.02 do the same with GMCAPI `GSP_SUSPEND` in place of the RPC.
- **nvdriver:** Booter Unload gets it only when the RPC succeeded (615: the request was sent) and the core reported that
  it is suspended. With 615 a report does not count when GSP-RM is marked fatal or the GPU is gone by the end of the
  same round; stock's `_kgspRpcDrainEvents` takes it before `_kgspRpcSanityCheck` looks. Nor does it count after a
  falcon request of GSP-RM failed, because GSP-RM shows the same mailbox bit while it waits for one. Otherwise the save
  fails and the normal teardown follows. `sleep_save_vram` reaches this on AD10x with 615, and `gsp_sleep_selftest=1` there, on
  GA10x with 615, on GA10x and AD10x with 620, and on Turing with 580, 615 and 620.
- **Why:** a state that GSP-RM did not finish must not be booted again.
- **Stock's likely reason:** guess: it has no other way on once the system goes to sleep.
- **Suspect it when:** a save fails with `GSP-RM did not save itself` where stock sleeps and resumes.
- **Code:** `src/nvidia/kernel/ga10x_gsp/sleep.rs` (`sleep_unload`), `Ga10xGsp::suspend_gmc`.
- **Status:** open.

### SD-56: programs are told of a lost GPU only on the quarantine paths, and not all of them

- **Stock**: `osHandleGpuLost` (580.178.04 `osinit.c`) runs wherever a register read finds the GPU gone. It logs
  Xid 79, posts `GPU_UNAVAILABLE` to the subdevices, writes `ROBUST_CHANNEL_GPU_HAS_FALLEN_OFF_THE_BUS` to every
  channel and wakes its listeners, whether the write worked or not. Callbacks of kernel clients run at once.
- **nvdriver**: the same notifications (`ChannelsEnd::Lost`), with these differences:
  - only where a lost GPU is quarantined: it was lost during a suspend, was found removed or revoked when the runtime
    ends, or had a PCIe error while its diagnostic node was open. An ordinary frozen PCIe error goes through the normal
    teardown: code 45, with access to the GPU;
  - no Xid 79 line;
  - a notifier in video memory is not written; the channel's listeners are woken all the same;
  - the driver's own copy channels (`uvm_kchan`, `ga10x_scrub`) get no code: nothing reads their notifiers, and a
    quarantined GPU takes no more work;
  - callbacks of kernel clients are queued, and normally dropped with the GPU's event state before they run;
  - the listeners of a notifier that cannot be written are woken all the same, without an error code.
- **Why**: the quarantine is the one place that knows of the loss and may not touch the GPU; callbacks cannot run under
  the RM API node lock, which it holds.
- **Stock's likely reason**: every program should hear of the loss as soon as anything notices it.
- **Suspect it when**: a program hangs, or reports Xid 45, after its GPU fell off the bus.
- **Code**: `gsp_route::fail_channels`, `ga10x_objects::write_notifier_slot`, `Ga10xGpu::quarantine_skipped_teardown`.
- **Status**: Open.

### SD-83: runtime D3 is opt-in, and with a client only as an idle sleep that is opt-in too

- **Stock**: `NVreg_DynamicPowerManagement` defaults to 3: the GPU powers down after a period of inactivity on Ampere or
  later notebooks (mode 2, fine-grained), and never elsewhere. Mode 1 (coarse-grained) powers it down while it is not
  initialized (580.178.04 `nv-reg.h:617-638`, `:969`). In mode 2 clients stay open: their video memory is kept in
  self-refresh or saved to system memory (`nv-reg.h:640-654`).
- **nvdriver**: `rtd3_enable=1` (default 0) allows runtime PM at probe, with an autosuspend delay of `rtd3_delay_ms`
  (default 500). Every open of a device node, kernel open and exported dma-buf keeps the GPU in D0, so it suspends only
  without a client, as stock's mode 1, and `power` reports `Enabled (coarse-grained)` as stock does for that mode
  (`dynamic-power.c:2779-2786`). The suspend stops the runtime worker and, as stock, leaves the choice of D3cold or
  D3hot to the PCI core. A GV100 that was opened stays in D0: its parked runtime worker holds the operation lock that
  the suspend needs. `NVreg_DynamicPowerManagement` has no effect.
  With `rtd3_idle=1` as well (default 0; GB20x with the 580 GSP-RM, AD10x with the 615 one) an open GPU that is unused
  sleeps too, as in stock's mode 2, and `power` reports `Enabled (fine-grained)`. Like stock, it looks every 5 s
  (`rtd3_idle_check_ms`), needs two unused looks in a row, takes the programs' BAR mappings away and waits 200 ms for an
  access before it sleeps. What differs from mode 2:
  - It always saves the used video memory to system memory, with the save of `sleep_save_vram` (SD-190), and powers all of
    the GPU off (stock's GCOFF). GC6, which keeps the memory in self-refresh, is not wired. With more than
    `rtd3_idle_vram_mb` (1024, stock's cap for GCOFF) in use the GPU stays awake, where stock uses GC6.
  - Any ioctl of the control, GPU, UVM and modeset nodes between two looks counts as use. In stock only one that runs during the look does, so there a program that
    polls NVML lets the GPU sleep and wakes it each time; here it keeps it awake.
  - It stays awake while a program has a GPU VA space in UVM (CUDA), video memory of any GPU is exported as a dma-buf, a head is
    lit, a KMS buffer has a BAR1 address, or something other than an open holds a runtime PM reference (`power/control`
    set to `on`). `power` names what blocked it at the last look.
  - Each of these ioctls wakes every armed GPU that is open, also one that is for another GPU, and fails with `EIO` while one of them does not
    come back.
  - Each wake-up boots GSP-RM again and queues the free client heap to be zeroed (`zero_heap_after_sleep`), as after a
    system sleep. The first `nvidia-smi` after a sleep took about 2.5 s on an RTX PRO 4000 Blackwell
    Laptop, 2 s of it GSP-RM's boot. Stock's GCOFF also loses the memory; its time is not measured.
  - One GPU sleeps at a time: there is one place for a saved state. `power` of the others says `another GPU asleep`.
  - In a sleep no monitor is detected by the GPU. An ACPI display notification (`0x80`, `0x81`) wakes it, and after each
    wake-up DRM looks at the connectors again.
- **Why**: a runtime suspend without a client forgets that the client heap is zeroed, so each resume zeroes all of it
  again (~95 GiB on GB202). That is too much to do by default. `rtd3_idle` has run on one GPU so far, an RTX PRO
  4000 Blackwell Laptop (`10de:2c39`).
- **Stock's likely reason**: guess: an idle notebook GPU costs battery life, and applications such as a compositor keep
  the GPU open for the whole session.
- **Suspect it when**: a GPU stays in D0 at idle (`rtd3_enable` is 0, a program still has it open without `rtd3_idle`, or
  it is a GV100), the first use after an idle time is slow, or, with `rtd3_idle=1`, a program loses its GPU context
  after an idle time or a monitor is not noticed.
- **Code**: `rtd3_enable`, `rtd3_idle` and `nv_rs_probe` in `kernel-open/nvidia/pci_driver.c` (comment
  `stock divergence SD-83`), `kernel-open/nvidia/idle_power.c`, `nv_rs_pci_pm_lend` and `nv_rs_pci_pm_hold_acquire` in
  `pci_adapter.c`, `IdlePolicy` in `src/nvidia/src/gpu/rtd3_pm.rs`. All of it needs `-DNV_RS_GPL_PM_RUNTIME=1` (SD-5223).
- **Status**: Open.

### SD-5274: the last power level from the firmware is applied again when the GPU starts
- **Stock:** an ACPI D-notifier (0xD1..0xD5) becomes `NV2080_CTRL_CMD_PERF_SET_AUX_POWER_STATE` at once
  (`RmHandleDNotifierEvent`). When RM is not up the event is lost, and RM asks the firmware for the present level at the
  next initialization (`RmRequestDNotifierState`, 580.178.04 `osapi.c`), and on a notebook also at each resume from
  standby or hibernation (`dynamic-power.c`). Its comment says that the call may fail if the firmware does not implement
  it.
- **nvdriver:** asks too, but first queues the last level it was told, also one that arrived while the GPU was off. It
  does not wait until that level is applied: an answer of the firmware replaces it, in the queue already when it comes
  before the worker runs. As for every level applied, the firmware then gets the POSTPOWERSTATE callback if it wants one,
  so it can see one at a start without having sent a notification.
- **Why:** firmware that does not answer would leave a GPU that wakes from runtime D3 or a system sleep without the limit
  that was set meanwhile. An MSI notebook (MS-16V5) was seen not to answer.
- **Stock's likely reason:** guess: it rarely misses one. While RM is initialized it takes a power reference for the event
  (`RmUnixRmApiPrologue`, `NV_DYNAMIC_PM_FINE`), which wakes a GPU in fine-grained runtime D3.
- **Suspect it when:** a notebook GPU keeps a low power level after a start although the firmware raised it without a
  notification.
- **Code:** `kernel-open/nvidia/acpi_power_adapter.c` (`nv_rs_acpi_replay_dnotifier`, comment
  `stock divergence SD-5274`).
- **Status:** open.

### SD-5270: the wait for the GPU's own boot comes before everything else
- **Stock:** waits for the end of the GPU's own boot (`kgspWaitForGfwBootOk_TU102`) in `kgspInitRm_IMPL` only after it has
  read the VBIOS and prepared the Booters and the GSP-RM image, and before `_kgspBootGspRm` lays out the video memory. At a
  resume it waits in `gpuPowerManagementResume`, after the sysmem flush buffer is programmed.
- **nvdriver:** waits at the start of `ga10x_gsp::boot`, before the check for an inherited WPR2 and all of `init`.
- **Why:** nvdriver reads WPR2 and the memory size before it loads the images. A GPU that comes out of D3cold is still
  booting then: on a GA103 the size read 0 and the end of WPR2 0xe00, so the start failed.
- **Stock's likely reason:** guess: the preparation takes time in which the GPU boots on.
- **Suspect it when:** a GPU that is no longer usable is refused after 2 s ("GFW boot did not complete") instead of at once.
- **Code:** `src/nvidia/kernel/ga10x_gsp.rs` (`boot`, comment `stock divergence SD-5270`).
- **Status:** open.

## DisplayPort link training

### SD-19: SET_MANUAL_DISPLAYPORT is not sent when a DP connector is probed
- **Stock:** `EvoMainLink`'s constructor (`dp_evoadapter.cpp:159-165`, 620.73.04) sends
  `NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT` (0x00731365, subdevice only) once per link so RM hands off the
  DisplayPort hardware.
- **nvdriver:** does not send it at probe unless `dp_manual_at_init=1` (default 0). The DSC path still sends it
  when a mode actually needs manual watermarks. Virtual fallback connectors are not probed as sinks.
- **Why:** the control latches manual DP for the whole GPU and disables RM's automatic UHBR/watermark path.
  Shipping it on by default would change every SST mode, not only the 4K120 failure under investigation.
- **Stock's likely reason:** DPLib owns link training from the moment the link object exists.
- **Suspect it when:** a mode that stock trains with manual watermarks is left on RM auto-watermarks; dmesg has
  no `DP_SET_MANUAL_DISPLAYPORT` at probe. Set `dp_manual_at_init=1` to send it at probe as stock does. It is still
  skipped, with the warning `skip SET_MANUAL_DISPLAYPORT at probe`, while any head is active or has detach or
  disable cleanup pending, so load the module with that setting rather than changing it on a running desktop.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_query_connectors`, `dp_manual_at_init`).
- **Status:** open.

### SD-20: DP_NOTIFY_LT does not bracket training
- **Stock:** 620 `EvoMainLink::train` (`dp_evoadapter.cpp` ~1446 and ~1676) sends
  `NV0073_CTRL_CMD_DP_NOTIFY_LT` (0x0073138f, 12 bytes: subdevice, displayId, `bLTInProgress` at offset 8).
  TRUE goes out before training when `link.lanes != 0`; FALSE goes out afterwards only if TRUE succeeded.
  The control is not in the 580 tree.
- **nvdriver:** sends the bracket only when `dp_notify_lt=1` (default 0) and the GMC ABI is selected
  (`NV_RS_KMS_ABI_FLAG_GMC`). A failing FALSE send is logged and does not fail the mode.
- **Why:** 580 RM does not implement the control, and whether 620's bracket changes the AUX 0x25 window is the
  live question. Default off keeps the current train sequence.
- **Stock's likely reason:** RM wants to know link training is in progress so it can hold off other DP work.
- **Suspect it when:** 620 link training behaves differently from stock around HPD or FEC and dmesg shows no
  `DP_NOTIFY_LT`. Set `dp_notify_lt=1` on a 620 GSP to match stock.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_ctrl_train`, `kms_dp_notify_lt_send`).
- **Status:** open.

### SD-21: a refused DP_CTRL retries once with FALLBACK_CONFIG, at the same rate
- **Stock:** `EvoMainLink::train` (`dp_evoadapter.cpp` ~1514-1659) clears `FALLBACK_CONFIG` before each
  `DP_CTRL`, sleeps `retryTimeMs`, and stops that inner loop after success or 3 tries or `retryTimeMs == 0`.
  The outer loop then sets `FALLBACK_CONFIG` and walks `lowerConfig` / `CR_DONE_LANE`, clearing the bit again
  before the next `DP_CTRL`.
- **nvdriver:** same inner loop (up to 3 calls, sleep `retryTimeMs` only while it is non-zero). After that,
  one `DP_CTRL` with `FALLBACK_CONFIG` (bit 14) at the same bw and lanes. No `lowerConfig` walk. With
  `TRAIN_PHY_REPEATER` set, this whole sequence runs once per target, from the last of N repeaters down to the
  sink, so one training makes up to 4 * (N + 1) `DP_CTRL` calls; the first target that still fails ends it.
  Downspread bits are set when a successful `GET_CAPS` says the GPU has no downspread. `TRAIN_PHY_REPEATER` is set
  when `bIsTrainPhyRepeater` is set, both repeater counts are valid and the DPCD count equals the DFP count,
  including 0 == 0. A failed `DFP_GET_INFO` leaves the DFP count invalid and the bit clear; a failed LTTPR read
  counts as a valid DPCD count of 0, as in stock.
- **Why:** the rate ladder is a second policy on top of the retry the 0x25 window needs. Keeping the existing
  same-rate fallback preserves the host tests and the previous DSC rollback behaviour.
- **Stock's likely reason:** a sink that fails clock recovery at the requested rate can still train at a lower one.
- **Suspect it when:** stock trains a lower rate after `DP_CTRL` fails and nvdriver either succeeds at the
  original rate via bit 14 or gives up. dmesg: `DP_CTRL bw=0x.. lanes=.. refused ... retrying with fallback`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_ctrl_train`, `kms_dp_ornament_cmd`).
- **Status:** open.

### SD-22: disconnected DP probes store fake DPCD without reading `NV_DPCD_REV`
- **Stock:** `DPCDHALImpl::notifyHPD(true)` (`dp_configcaps.cpp:1014-1054` in 580.105.08, `:1150-1169` in 620.73.04)
  calls `parseAndReadCaps` and, while `dpcdOffline`, tries again up to 3 times (4 attempts total).
  `notifyHPD(false)` reads `NV_DPCD_REV` (16 AUX retries) and calls `populateFakeDpcd` only when that read fails.
- **nvdriver:** probe and hotplug now run 1 initial attempt plus up to 3 retries (4 total attempts, matching stock
  `faultyRetries = 3`) on the primary DPCD reads (`0x000e` and the 16-byte capability block at `0x2200` or `0x0000`)
  before installing fake DPCD (revision 1.1, HBR3 x4, the `populateFakeDpcd` ceiling) and dropping the previous slot.
  While `dp_link_down_mask` is set (DPMS D3 sleep) with an unchanged per-display unplug sequence (`dp_unplug_seq[bit]`,
  bumped from the hotplug callback's `unplug_mask`), a failed primary read still returns immediately and preserves the
  previously live slot intact without burning extra AUX retries, and failed optional reads (`0x02211` wake timeout,
  DSC/FEC, UHBR, EDID-WAR) keep their previously live values only when the sink identity (16-byte primary DPCD block
  plus readable EDID bytes `8..15`) matches, so sleeping-sink probes preserve caps without merging stale capabilities
  into a replacement monitor or disturbing unrelated sleeping displays. Outside D3, a failed DSC, FEC, UHBR or
  LTTPR read keeps the real rate and lanes; without the DSC and FEC bytes the sink counts as having no DSC. A
  disconnected DP display (`connected == false`) is still stored as fake without probing `NV_DPCD_REV`. Validation
  and training use these stored capabilities and do not read them again. Other AUX traffic remains: DPCD `0x600` (sink
  power) on DPMS and the switch away from the firmware's SST mode, DPCD `0x119` (extended wake-timeout grant) on DPMS
  OFF, DPCD `0x202`..`0x204` (lane status) on DPMS ON lost-link checks, and the DSC and FEC enables.
- **Why:** the connected-sink retry gap is now closed to match stock's `faultyRetries = 3` for slow-settling eDP/LG
  panels (not yet re-verified on physical hardware); disconnected displays intentionally skip the 16-retry `REV` probe
  to avoid unnecessary AUX timeouts on empty ports.
- **Stock's likely reason:** `dp_configcaps.cpp:1018-1028` states that `notifyHPD(false)` checks whether DPCD is still
  alive and otherwise populates fake DPCD for EDID-locked fake devices (no real DPCD); for `notifyHPD(true)`,
  `:1038-1044` cites slow-settling eDP and LG panels needing up to 3 retries.
- **Suspect it when:** a disconnected port with a live AUX responder is marked fake without checking `NV_DPCD_REV`, or
  a mode that needs DSC is rejected with `live` caps because an optional DSC/FEC read failed.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_refresh_sink_caps_locked`,
  `kms_dp_load_asleep_live_sink`, `kms_dp_edid_identity_matches_locked`, `kms_dp_refresh_sink_caps_gsp`,
  comment `stock divergence SD-22`), `kernel-open/nvidia-modeset/dp_sink_caps.h`.
- **Status:** partially closed (connected `notifyHPD(true)` 3-retry loop implemented; disconnected `REV` probe still open).

### SD-4854: DisplayPort/eDP DPMS propagates errors, guards shared SORs, honors full u16 wake timeout in one retry layer, skips DP 1.0 ON reads, and omits post-wake Adaptive-Sync

- **Stock:** `nvRmSetDpmsEvo` (580.178.04 `src/nvidia-modeset/src/nvkms-rm.c:2333-2342`) calls
  `nvDPDeviceSetPowerState` (`src/nvidia-modeset/src/dp/nvdp-device.cpp:34-74`) and unconditionally returns
  `TRUE`. `DeviceImpl::setPanelPowerParams` (`src/common/displayport/src/dp_deviceimpl.cpp:1240-1370`) reads
  `0x00600` on ON without a DP version check (`dp_deviceimpl.cpp:1258-1262`, `dp_configcaps.cpp:2096-2120`),
  still calls `configurePowerState(false)` (`MAIN_LINK_CTRL(POWERDOWN)`) even when `setPowerState(PowerStateD3)`
  fails (skipping it only when `isMultistream()` is set) and ignores `configurePowerState(false)` failures,
  continues to `setPowerState(PowerStateD0)` after an assertion if eDP `configurePowerState(true)` fails, and
  relies on `DPCDHALImpl::setPowerState` (`dp_configcaps.cpp:1822-1895`) looping
  `while (timeout.valid() || retries < 40)` over nested `AuxRetry` (up to 7 defer retries × 3 RM attempts per
  outer try) while storing the wake timeout in an `NvU8` (`dp_configcaps.cpp:1824-1827`, truncating values above
  255 ms such as `0xff -> 5100 ms` to `236 ms`; defined DP 1.4 values end at 100 ms, `dpcd14.h:453-458`).
  `nvDPDeviceSetPowerState` also re-enables Adaptive-Sync (`DPCD 0x107`, Bug 200488547) after powering on a VRR
  head.
- **nvdriver:** `kms_dp_set_power_state_gsp` / `kms_dp_write_power_state_locked` match stock on DP 1.0 OFF
  (skipping `0x00600` and powering down the main link), disconnected sinks (immediate success with zero AUX
  traffic, including confirmed-disconnected sinks with an active head), unconditional `0x02211` extended-wake
  reads, EDID `disableDpcdPowerOff` WAR early return (AUO `0xAF06` `0x109B`/`0x119B`, HP `0xF022` `0x192F`),
  eDP attach power-up (`kms_dp_prepare_modeset_power_locked`), lost-link detection (`0x00731360` + DPCD
  `0x00202..0x00204`), and retrying every non-ACK result on `0x00600` with a >= 40-try floor, with five
  deliberate divergences:
  1. **Error propagation and attribute rollback:** failed `0x00600` writes, failed eDP `MAIN_LINK_CTRL(POWERUP)`,
     failed `MAIN_LINK_CTRL(POWERDOWN)` (when `0x00600` was not written and `GET_EDP_DATA` did not confirm the
     panel was already off or in D3), and failed wake retrains / DSC plan mismatches (including repeated DPMS ON while
     `hw_detach_pending` awaits a full modeset) return `-EIO` so `nv_rs_modeset_set_dpy_attribute` rolls the
     DPMS attribute back to its previous value; when D3 `0x00600` fails, `MAIN_LINK_CTRL(POWERDOWN)` is skipped
     so the link stays consistent with the rolled-back ON attribute.
  2. **Shared-SOR guard:** `kms_dp_sor_shared_with_other_dpy_locked` skips `MAIN_LINK_CTRL(POWERDOWN)` when
     another active head shares the same SOR (nvdriver does not implement MST `isMultistream()` groups yet).
  3. **Full `u16` wake timeout & single-layer retry ceiling:** `kms_dp_write_power_state_locked` keeps the full
     `u16` `wake_timeout_ms` up to 5100 ms (without stock's `NvU8` truncation) and retries directly via
     `kms_dp_aux_xfer_once_gsp` with a 40-try floor and a 6000-try runaway-clock guard rather than nesting 7×3
     retries per outer try. Note: a non-standard sink advertising `0xff` (5100 ms) can hold `commit_lock` and
     `dp_aux_lock` for up to 5.1 s on a dead wake.
  4. **DP 1.0 ON skips `0x00600` read:** when `!can_dpcd_power` (DP 1.0 sink), DPMS ON skips reading `0x00600`
     and relies on `dp_link_down_mask` and `kms_dp_link_is_lost_locked()` to decide whether to retrain.
  5. **Adaptive-Sync post-wake re-enable omitted:** nvdriver does not program VRR or DPCD `0x107` yet, so
     `nvDPLibSetAdaptiveSync` is not called after D0 wake.

  **Active-head retrain path after `SD-2334` (`#2334`):** because `SD-2334` now turns off any running head
  before modeset link training, DPMS ON (`kms_dp_set_power_state_gsp` -> `kms_train_dp_link_locked`) is the
  remaining path that retrains an active head in place under SOR flush mode (matching stock
  `dp_deviceimpl.cpp:1361` / `assessLink()`). It matches stock's live-head flush-mode protection
  (`dp_connectorimpl.cpp:4611-4613, 6001-6008`, `dp_evoadapter.cpp:1020-1021`, `dp_evoadapter2x.cpp:631-635`):
  never training a live head when flush mode is refused, and attempting `FAKE_LINK_TRAINING_DONOT_TOGGLE_TRANSMISSION`
  (DP 1.x bit 11 / DP 2.x bit 19, ignoring reply `err` bits on DP 2.x fake stages as in stock) before leaving
  flush mode on a failed retrain across UHBR, DSC, and uncompressed SST (the pre-existing DP 2.x UHBR helper
  still omits stock's `RESET_LINK` and stage-completion polling, `dp_evoadapter2x.cpp:477, 714-757, 862-874, 1100-1217`).
  On the DSC failure path, fake link training omits `ENABLE_FEC_TRUE` (whereas stock's `getMaxLinkConfig()` carries
  `bFECEnable`; per `ctrl0073dp.h:351-358`, `ENABLE_FEC` only writes sink `FEC_READY` without changing GPU-side FEC
  during training, and the failure path attempts to clear `FEC_READY` immediately afterward; if that AUX write
  fails, the bit stays set until a later teardown retries it). Note: `#2334` observed GSP-RM
  returning `0xffff` on live-head `DP_CTRL` on an RTX 2080 (TU104) without a prior `MAIN_LINK_CTRL(POWERDOWN)`;
  if GSP-RM also returns `0xffff` on DPMS ON on Turing, the driver attempts fake link training before leaving
  flush mode (ignoring the fake-training result, as in stock — so if GSP-RM also refuses fake `DP_CTRL`, flush
  mode is still left without a programmed link) and DPMS ON returns `-EIO` with attribute rollback (and
  `hw_detach_pending` for DSC heads).

  Additionally, when post-detach or device-close DSC cleanup (`kms_dp_teardown_dsc_gsp`) temporarily wakes a
  DPMS-OFF sink to clear DPCD `0x00160`/`0x00120`, `kms_dp_restore_sleep_locked()` restores DPCD `0x00600` D3
  and eDP `MAIN_LINK_CTRL(POWERDOWN)`. Because the DPMS attribute is already OFF and the head is already detached,
  `kms_dp_restore_sleep_locked()` still sends eDP `POWERDOWN` even if the D3 write fails (matching stock
  `dp_deviceimpl.cpp:1240-1370`) without requiring an active-head shared-SOR guard. Unlike stock, which ignores
  sleep-restore failures, `kms_dp_teardown_dsc_gsp()` records any failed D3 or eDP `POWERDOWN` restore in
  `dsc_teardown_sleep_mask` and returns `false` so subsequent cleanup retries finish sleep restoration without
  repeating DPCD `0x00160`/`0x00120`; on head disable, that causes the disable path to return `-EBUSY` (DRM
  retries up to 3 times and logs a failed disable if still failing; a subsequent cleanup retry, disconnect probe,
  or non-DSC/UHBR modeset clears `dsc_teardown_sleep_mask` directly, while a subsequent DSC modeset clears
  `dp_link_down_mask` so any retained `dsc_teardown_sleep_mask` bit retires as a no-op on the next teardown
  without putting the awake sink to sleep). The same `dsc_teardown_sleep_mask` / `kms_dp_record_rollback_cleanup`
  mechanism also restores sleep when a modeset wakes a DPMS-OFF sink and then aborts (either after failed link
  training in `kms_train_dp_link_gsp`, or after a post-training ring-space abort in `kms_hw_commit_head`, which
  re-arms `dp_link_down_mask` unless the sink was disconnected or another head owns it), retaining a retry
  obligation in `dsc_teardown_sleep_mask` and `hw_pending_cleanup_dpy_mask` if sleep restoration fails.
- **Why:** returning `-EIO` prevents userspace from believing DPMS succeeded when the sink stayed off or DSC
  retraining failed (and keeps attribute state aligned with hardware); tracking failed post-detach sleep restores
  in `dsc_teardown_sleep_mask` avoids silently leaving a DPMS-OFF sink awake in D0 after DSC cleanup; the
  shared-SOR guard prevents blanking a second active output on the same SOR; keeping `u16` avoids truncating
  valid extended wake-timeout encodings and the 6000-try guard bounds a stalled clock without cutting off a
  5.1 s wake; DP 1.0 sinks do not implement `0x00600`; VRR/DPCD `0x107` is not yet implemented.
- **Stock's likely reason:** guess: NVKMS treats DPLib DPMS as fire-and-forget (`void nvDPDeviceSetPowerState`),
  relies on MST group tracking and nested `AuxRetry` layers inside DPLib, and `NvU8` timeout truncation in
  `dp_configcaps.cpp:1824` was unintentional since DP 1.4 defined values stop at 100 ms.
- **Suspect it when:** a client expects `NV_KMS_DPY_ATTRIBUTE_DPMS` on DP to succeed despite AUX/powerdown/retrain
  failure, a head disable on a DPMS-OFF DSC sink returns `-EBUSY` because post-detach D3 or eDP `POWERDOWN`
  restoration failed (`dsc_teardown_sleep_mask`), a sink reporting `0x2211 > 12` holds `commit_lock` for up to
  5.1 s during a failing wake, a panel requires more than 6000 single-layer `0x00600` retries to wake, a DP 1.0
  sink expects a `0x00600` read on ON, or a VRR monitor loses `MSA_TIMING_PAR_IGNORE_EN` (`DPCD 0x107`) across a
  DPMS cycle once VRR is implemented.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_write_power_state_locked`,
  `kms_dp_wake_if_down_locked`, `kms_dp_restore_sleep_locked`, `kms_dp_mark_sleep_restore`,
  `kms_dp_teardown_dsc_locked_ex`, `kms_dp_dpy_owned_by_other_head`, `kms_dp_record_rollback_cleanup`,
  `kms_dp_sor_shared_with_other_dpy_locked`, `kms_dp_head_is_live`, `kms_dp2x_run_stages_gsp`,
  `kms_train_dp2x_uhbr_gsp`, `kms_dp_fake_train_locked`, `kms_train_dp_link_locked`,
  `kms_dp_set_power_state_gsp`, `kms_dp_prepare_modeset_power_locked`, comment `stock divergence SD-4854`),
  `kernel-open/nvidia-modeset/dp_sink_caps.h`.
- **Status:** open.

### SD-44: AUX sequences are serialized per output, not under one global lock
- **Stock:** NVKMS runs every ioctl, KAPI call and deferred work item, hotplug included, under one `nvkms_lock`
  (`nvidia-modeset-linux.c:549-553, 1073`, 620.85.02). The RM hotplug callback only schedules that work
  (`nvkms-rm.c`, `ReceiveHotplugEvent`). No two DisplayPort AUX sequences of any two outputs ever overlap.
- **nvdriver:** one mutex per output (`dp_aux_lock`) covers a capability refresh, a link training with its DSC and
  FEC enable, a DSC/FEC teardown and an EDID read. Sequences of different outputs may overlap. The hotplug callback
  only schedules work, as in stock, on a queue that a system suspend freezes. Plug events that arrive before that work
  runs are merged into one, which can name several outputs. Not covered: AUX transfers that RM clients issue themselves,
  and any that GSP-RM does inside the probe's `GET_CONNECT_STATE`.
- **Why:** training can take over a second. A device-wide lock would let the AUX refresh of one output hold up the
  modeset, and with it `commit_lock` and the page flips, of another.
- **Stock's likely reason:** guess: one lock for all of NVKMS is simple, and DPLib was not written to be reentrant.
- **Suspect it when:** AUX transfers or training fail only while a second DisplayPort output is probed or trained.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`dp_aux_lock`, `kms_dp_aux_mutex`,
  `kms_hotplug_work_fn`).
- **Status:** open.

## Display

### SD-51: no SW_SET_MCLK_SWITCH around the UPDATE when a window gains or loses its surface
- **Stock:** on Turing (C57D core, C57E window) `EvoFlipTransitionWARC5` (580.178.04 `nvkms-evo3.c:4874`, 620.85.02
  `:4644-4667`) marks each window that goes from no surface to a surface or back. `UpdateWindowC3` (580.178.04
  `nvkms-evo3.c:2950-2968`, 620.85.02 `:2895-2913`) then sends the software method `NVC57E_SW_SET_MCLK_SWITCH`
  (0x02b4, `clc57esw.h`) with FALSE before that window's UPDATE and with TRUE after it. The comment there says that this
  tells RM to apply a workaround for hardware bug 2193096. The Volta, Ampere and later versions of the hook are empty.
- **nvdriver:** sends the UPDATE alone in both directions: the window-off of a head that loses its primary framebuffer
  or is detached, and the first flip after it or after a modeset.
- **Why:** not implemented yet. The method is handled by RM, not by the display engine, and nobody has checked here
  what RM does with it.
- **Stock's likely reason:** the source names only the bug number. Guess, from the method's name: a memory clock switch
  while a window starts or stops fetching can underflow the display or hang the switch.
- **Suspect it when:** a Turing GPU shows a flash, an underflow or a stuck memory clock change at the moment a screen
  gets its first framebuffer or loses it, and not during ordinary flips.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_hw_kick_window_update`).
- **Status:** open.

### SD-242: sole-GPU `ALLOC_DEVICE` and clientless permission keys fall back to enumeration index when RM `0x00000205` cannot answer
- **Stock:** in 580.178.04 `nv-modeset-kernel.o_binary` `_nv003166kms` (`nvkms-rm.c` `nvRmAllocDeviceEvo`,
  `.text+0x62e47..0x62fd3`, `0x63280..0x636bb`) and 620.85.02 `nvRmAllocDeviceEvo` (`.text+0x89567..0x89874`,
  `0x89f38..0x89f99`), an explicit `rmDeviceId != 0xffff` queries `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS` (`0x00000201`)
  and `NV0000_CTRL_CMD_GPU_GET_ID_INFO` (`0x00000202`) on RM's client, opening only attached GPUs whose
  `deviceInstance == rmDeviceId` and failing `0x0080` (`NV01_DEVICE_0`) allocation if none matches. Even the
  `rmDeviceId == 0xffff` sole-GPU path opens the single enumerated GPU and then requires `0x00000202` to succeed
  (`.text+0x6366f..0x63699`).
- **nvdriver:** when `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2` (`0x00000205`) answers for at least one enumerated GPU, or
  when more than one GPU is enumerated (or a sole GPU is requested under a nonzero `rm_device_id`),
  `kms_open_for_rm_device` matches strictly by RM's `deviceInstance` and fails closed (`-ENOENT` when no answering GPU
  matches `rm_device_id`; `-EPROTO` when RM returns an out-of-range `deviceInstance >= NV_RS_KMS_MAX_GPUS`; `-ENODATA`
  when no GPU answers on a multi-GPU host or for a nonzero `rm_device_id` on a single-GPU host; `-ENODEV` if the opened
  device lacks a pinned `rm_open` attachment, has no live RM client, or its pinned instance does not match). Likewise,
  `kms_resolve_rm_device_instance` requires `0x00000205` to succeed during display-session setup, and on any RM-attached
  device (`rm_open` or `h_client != 0`) `kms_device_perm_rm_inst` requires a valid `0x00000205` query to establish its
  latched permission key (reusing that latched key for later permission operations without re-querying RM). Only pure
  clientless software/offline paths (`!rm_open && h_client == 0` with `-ENODATA` from RM) fall back to the enumeration
  index: `kms_open_for_rm_device` for `rm_device_id == 0` when a single GPU is enumerated and `0x00000205` answers for
  none (still requiring pinned `rm_open` + `deviceInstance == 0` if `kms_open_device` attaches to RM), and
  `kms_device_perm_rm_inst` via `kms_find_device_instance_strict` on a clientless software KMS device that never
  attached to RM (on either single- or multi-GPU hosts).
- **Why:** headless, virtual-display, and offline unit-test fixtures exercise `NVKMS_IOCTL_ALLOC_DEVICE` and DRM
  permission grants without an attached RM session answering `0x00000205`, while `ALLOC_DEVICE` opens on multi-GPU hosts
  (and nonzero sole-GPU requests), out-of-range RM replies, and all RM-attached KMS devices fail closed rather than
  risking cross-GPU binding or cross-GPU grant revocation.
- **Stock's likely reason:** Guess: stock NVKMS has no offline unit-test or clientless placeholder mode
  (`nv_drm_dev_load` refuses `-ENODEV` when `nvKms->allocateDevice` fails, 580.178.04 `nvidia-drm-drv.c:711`, SD-62).
- **Suspect it when:** on a single-GPU host where the GPU never attaches to RM (`!rm_open && h_client == 0`),
  `ALLOC_DEVICE(0)` opens that clientless device by enumeration index `0` instead of refusing it, or on a single- or
  multi-GPU host a clientless placeholder KMS device (`!rm_open && h_client == 0`) keys DRM permission grants/revokes by
  its PCI enumeration index via `kms_find_device_instance_strict` rather than an RM `deviceInstance`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_rm_query_device_instance`, `kms_device_perm_rm_inst`,
  `kms_open_verified_rm_device`, `kms_open_for_rm_device`).
- **Status:** open.

### SD-53: a window-off is confirmed from the armed window state, and a stuck window is not forced idle
- **Stock:** before it frees a surface, `nvEvoClearSurfaceUsage` (620.85.02 `nvkms-flip.c:1187-1215`) syncs the core
  channel and every window channel with `nvRMSyncEvoChannel`, up to 2 s each. To idle layers, `nvIdleLayerChannels`
  (`nvkms-flip.c:1078-1180`) asks RM for up to 0.5 s whether methods are pending and then forces the channel idle.
- **nvdriver:** after the window-off of a head that loses its primary framebuffer, the commit waits until the channel has
  read its methods (at least 40 ms) and until the armed surface in the window's user area is zero (at least 100 ms).
  On a timeout it returns `-ETIMEDOUT`; nvidia-drm warns, and DRM still frees the framebuffer. Until the window-off is
  confirmed or a new surface is sent, every later commit that keeps the head on without a surface waits again, cursor
  moves included: a head whose window is stuck feels frozen. A detach of the head waits for the window too, in a commit
  with the commit lock held, and goes on after a timeout (SD-89).
- **Why:** the armed state answers the question directly, without an RPC, and the methods being read does not mean that
  they took effect.
- **Stock's likely reason:** guess: one path for all channels, and a surface must never be freed while it is in use.
- **Suspect it when:** `flip commit failed (-110)` appears when a program exits or removes its framebuffer, or the screen
  shows foreign memory after it.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nvdisp_win_wait_off`, `kms_commit_head`).
- **Status:** open.

### SD-62: a GPU with displays but no display channels is registered without connectors
- **Stock:** when the Core or a Window channel cannot be allocated, `nvAllocDevEvo` fails with
  `NVKMS_ALLOC_DEVICE_STATUS_CORE_CHANNEL_ALLOC_FAILED` (580.178.04 `nvkms-evo.c:9237`), and `nv_drm_dev_load`
  returns `-ENODEV` (`nvidia-drm-drv.c:711`). There is no DRM device.
- **nvdriver:** without the Core channel the DRM device is still registered, with its render node and without
  connectors. The firmware framebuffer keeps the console.
- **Why:** display bring-up of GPUs that run without GSP-RM is not complete, and rendering and compute work without it.
- **Stock's likely reason:** guess: stock has no GPU on which the channels are expected to fail.
- **Suspect it when:** a GPU with monitors shows no connector. dmesg: `no display channels, so displays 0x.. are not offered`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_query_connectors`),
  `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_drm_register_gpu`).
- **Status:** open.

### SD-241: BAR1 kernel `vmap` is restricted to `drm_fbdev_ttm`, refuses PRIME export, and retries forced system memory on `-ENOMEM`, dynamic BAR1, or other kernel clients
- **Stock:** in 580.178.04 `nvidia-drm-drv.c:2074-2078` and `nvidia-drm-gem-nvkms-memory.c:194-209, 325-387` (and
  620.85.02), `nv_drm_dumb_create` allocates every dumb buffer with `useVideoMemory = nv_dev->hasVideoMemory`, maps a
  persistent write-combined BAR1 pointer (`pWriteCombinedIORemapAddress`) up front (failing `nv_drm_dumb_create`
  outright if video-memory allocation or BAR1 mapping fails), and returns that BAR1 pointer from
  `__nv_drm_gem_nvkms_prime_vmap` for any caller without active-vmap drain tracking or a system-memory retry.
- **nvdriver:** `nv_rs_gem_vmap_locked` refuses direct BAR1 kernel `vmap` (`-EOPNOTSUPP`) on userspace and untagged GEM
  objects (#1525). Only the DRM device's registered `drm_fbdev_ttm` `drm_fb_helper` client (`nv_rs_is_fbdev_ttm_client`,
  whose damage worker copies from a `vzalloc` shadow buffer via transient `vmap_local`/`vunmap_local` pairs) is tagged
  `is_fbdev_client`: it refuses PRIME export (`-EOPNOTSUPP`), tracks `fbdev_vmap_active` so BAR1 revocation waits for
  in-flight blits to drain before `iounmap`, asks for memory in the static BAR1 window only
  (`NV_RS_KMS_ALLOC_STATIC_BAR1`), and retries `NV_RS_KMS_ALLOC_FORCE_SYSMEM` when that allocation
  returns `-ENOMEM` (no static window, or it is full) or unscannable system memory.
  Non-`fbdev_ttm` in-kernel DRM clients (such as `drm_log`, or `drm_fbdev_generic` on older kernels) allocate directly
  with `NV_RS_KMS_ALLOC_FORCE_SYSMEM` and `is_fbdev_client = false` so persistent kernel `vmap`s stay on page-backed
  system memory. On `C97E+` display GPUs, forced-sysmem scanout fails closed before GEM initialization if a
  single-segment DMA mapping (`fbdev_sgt`) cannot be built.
- **Why:** prevents untrusted or persistent kernel BAR1 mappings from outliving BAR1 revocation or GPU hot-unplug (#1525)
  and keeps the fbdev console working across suspend/resume on small-BAR1 GPUs and above `MAX_PAGE_ORDER` on static-BAR1
  GPUs.
- **Stock's likely reason:** Guess: stock assumes a GPU is not hot-unplugged or BAR1-revoked while a PRIME or kernel
  `vmap` consumer holds `pWriteCombinedIORemapAddress`.
- **Suspect it when:** a non-`fbdev_ttm` kernel DRM client (e.g. `drm_log`) or a `C97E+` forced-sysmem fallback fails
  `-ENOMEM` above single-segment DMA / `MAX_PAGE_ORDER` contiguous system-memory limits, an importer of a userspace dumb
  buffer receives `-EOPNOTSUPP` on kernel `vmap`, or `drm_fbdev_ttm` falls back to system memory on a small-BAR1 GPU
  (no room in the static window).
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_has_c97e_window`, `nv_rs_free_fbdev_sgt`,
  `nv_rs_gem_create_nvkms_ext`, `nv_rs_fbdev_unmap_bar1`, `nv_rs_gem_vmap_locked`, `nv_rs_gem_prime_export`,
  `nv_rs_is_fbdev_ttm_client`, `nv_rs_fbdev_mem_needs_sysmem`, `nv_rs_dumb_create`).
- **Status:** open.

### SD-88: from window class C97E on, the primary plane scans out an imported buffer with one DMA segment
- **Stock:** on a GPU with video memory, a framebuffer outside it gets no NVKMS surface (580.178.04
  `nvidia-drm-fb.c:167-169`, `236-238`), and the plane check returns `-EINVAL` (`nvidia-drm-crtc.c:1178-1181`).
- **nvdriver:** the same refusal up to Ada, and for the cursor plane on every class. From C97E (Blackwell) on, the
  primary plane shows a dma-buf with one DMA segment by its DMA address.
- **Why:** the window takes an address there instead of a context DMA, and this path existed before the refusal.
- **Stock's likely reason:** guess: system memory may not meet the display's bandwidth and latency needs.
- **Suspect it when:** a Blackwell screen underflows or shows garbage while a compositor shows another GPU's buffers.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_import_scannable`).
- **Status:** open.

### SD-98: teardown stops the display FE by clearing the instance memory pointer, and the next session writes it back
- **Stock:** RM writes the display instance memory pointer (FE `0x610010` enable and aperture, `0x610014` address >> 16)
  once, at GPU state init, through `NV2080_CTRL_CMD_INTERNAL_DISPLAY_WRITE_INST_MEM` (620.85.02
  `disp_inst_mem.c:362-399`, `instmemStateInitLocked`); it is not written on a channel allocation. nvidia-modeset
  never touches the FE: it frees its channels through RM.
- **nvdriver:** when the last NVKMS client of a GPU closes, teardown keeps `0x610010`/`0x610014` live through
  pushbuffer detach (`nv_rs_modeset_gsp_detach_pushbuf`) and RM channel/client free (`#2048`), then saves the values
  it read per GPU in `nvidia_rs.ko` (`nv_rs_modeset_save_disp_instmem` via `kms_save_disp_instmem`) and clears both
  registers before freeing pushbuffer DMA (`#1181`). Keeping the table in `nvidia_rs.ko` preserves it across
  `rmmod`/`insmod nvidia_rs_modeset` while GSP-RM stays live, and `pci_driver.c` clears the GPU's slot on remove,
  PM suspend teardown, and FLR so a fresh GSP boot never restores a stale pointer. The next display session on that
  GPU writes them back, address first, before its first RM object, only while both registers still read 0.
- **Why:** the clearing keeps the FE from polling channel memory that is being freed, so the next driver can allocate
  its core channel (on TU106 stock's core channel alloc failed with `NV_ERR_TIMEOUT` after a session that scanned
  out). Without the write-back every later session in the same `nvidia_rs.ko` load—including after reloading
  `nvidia_rs_modeset.ko`—fails: `[O]` on RTX 3090 (GA102) and RTX 3070 Ti Laptop GPU (GA104) the new core channel
  stopped at GET `0x50` of PUT 200 ("core channel init did not complete", no windows, ALLOC_DEVICE `-EIO`).
- **Stock's likely reason:** RM owns the register for the GPU's lifetime and nothing else writes it.
- **Suspect it when:** a display session after the first one in a load logs "core channel init did not complete", or
  "display instance memory pointer restored" is followed by display faults (the kept pointer no longer matches RM's
  instance memory, for example after a GPU reinit that left both registers 0).
- **Code:** `kernel-open/nvidia/modeset_iface_exports.c` (`nv_rs_modeset_save_disp_instmem`,
  `nv_rs_modeset_get_disp_instmem`, `nv_rs_modeset_clear_disp_instmem`), `kernel-open/nvidia/pci_driver.c`,
  `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_put_device_locked`, `kms_save_disp_instmem`,
  `kms_restore_disp_instmem`).
- **Status:** open.

### SD-15: SET_FLIPLOCK_GROUP is refused
- **Stock:** 580 command 60 validates ownership and active heads, checks channel idleness, and replaces overlapping requests. A request can succeed before a matching hardware lock group exists. The Linux wrapper maps a false dispatch result to `-EPERM`. See the [binary analysis and oracle](../analysis/closed-driver-580/fliplock.md).
- **nvdriver:** returns `-EINVAL` for every request, with a one-time warning for a non-null address and size 328. Both success and rejection differ from stock.
- **Why:** nothing in `nvidia_rs_modeset` drives fliplock yet.
- **Stock's likely reason:** guess: fliplock keeps multi-head flips from tearing across CRTCs that share a swap group.
- **Suspect it when:** a multi-head or framelock client (nvidia-settings, a VR compositor) fails to lock flips; dmesg shows "SET_FLIPLOCK_GROUP ... refused".
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_modeset_set_fliplock_group`).
- **Status:** open.

### SD-33: 620 clients cannot subscribe to NVKMS events
- **Stock:** 620 `DECLARE_EVENT_INTEREST` selects the events a file queues, and `GET_NEXT_EVENT` drains them. `DECLARE_DYNAMIC_DPY_INTEREST` succeeds without doing anything (620.85.02 `nvkms.c`: `DeclareEventInterest`, `GetNextEvent`, `DeclareDynamicDpyInterest`).
- **nvdriver:** all three return `-EINVAL` to a client that allocated its device with a 620 version string. 580 clients are served.
- **Why:** the 620 `GET_NEXT_EVENT` layout is not ported. If a subscription were accepted, the first hotplug would leave `poll()` readable for ever. For the same reason interest that a client declared before its first `ALLOC_DEVICE` queues nothing once that call selects the 620 ABI.
- **Stock's likely reason:** not applicable, this is a missing port.
- **Suspect it when:** a 620 client does not notice a monitor being plugged in or removed; dmesg shows "620 NVKMS cmd 15" or "cmd 32 ... not ported".
- **Code:** `src/nvidia/src/nvkms/mod.rs` (`CMD_615_TO_580`), `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_modeset_broadcast_hotplug_event`).
- **Status:** **Closed** by commit 884f1b0417ce (#3536): every release queues events, and
  `nv_rs_modeset_get_next_event` returns them in the layout of the client's release.

### SD-3438 — bounded NVKMS hotplug notifications

- **Stock:** Each DPY_CHANGED event names one display. The driver queues events on a per-open list
  (580.178.04 modeset object, `.text+0x1af0` and `.text+0x1050`, and 620.85.02 `SendDpyEventEvo`).
- **nvdriver:** A file holds 15 pending hotplug masks. Readers take one display ID at a time, lowest bit first.
  A full queue drops the next mask. An unplug with no known display ID produces one event with ID zero.
- **Why:** The worker receives a combined plug mask that can be empty on unplug. The fixed ring avoids
  allocating under the open-file spinlock.
- **Stock's likely reason:** Identifying each display lets the client refresh only the outputs that changed.
- **Suspect it when:** a burst of hotplugs loses changes or an unplug requires a full rescan.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_modeset_queue_dpy_changed` and
  `nv_rs_modeset_get_next_event`).
- **Status:** Open. The queue is bounded and the callback cannot identify every unplug.

### SD-3536: a mode is valid only with RGB output at 8 or 10 bits

- **Stock:** since 615, `VALIDATE_MODE` and `VALIDATE_MODE_INDEX` take a `dpyOutputColor` (color format and bits per
  component). A mode is invalid when the output cannot have that color (615.71.09 `nvkms-modepool.c`:
  `GetDpyOutputColor`, `ValidateDpyOutputColor`). Stock's outputs can be RGB with 6 to 12 bits, YCbCr 4:2:2 and
  YCbCr 4:4:4.
- **nvdriver:** checks a request the same way against the outputs it has: RGB with 8 or 10 bits, as far as the EDID
  says that the display takes the depth and a DisplayPort link carries the mode with it. YCbCr, 6 and 12 bits are
  never valid, and on a display that takes 6 bits only neither is RGB without a depth, which stock answers with 6 bits.
  The depth comes from the EDID's base block and its HDMI vendor block, not from a DisplayID 2.0 block.
  Whether an HDMI link carries a mode at 10 bits is not looked at, as without a color.
- **Why:** a client that is told a mode is valid with YCbCr would get RGB.
- **Stock's likely reason:** not applicable, the other outputs are a missing port.
- **Suspect it when:** a 615 or later client offers no mode with YCbCr, none with 10 bits on a monitor that has them, or
  none at all on a 6-bit DisplayPort panel.
- **Code:** `src/nvidia/src/nvkms/modes.rs` (`requested_output_bpc`), `kernel-open/nvidia-modeset/nvidia_rs_modeset.c`
  (`nv_rs_modeset_output_color_valid`), comment `stock divergence SD-3536`.
- **Status:** open.

### SD-3857 — DisplayID formula timings in short payloads and after incomplete blocks

- **Stock** 580.178.04 added no 2560×1440 at 240 Hz timing for a single Type IX or X record in a 9- or
  120-byte DisplayID 2.0 payload. It added that timing at 121 bytes. In a 121-byte payload, a block with five data bytes
  hid the following valid block of the same type. These are offline instruction emulation results from
  `_nv000681kms` with synthetic EDIDs (Type IX `_nv003328kms`, Type X `_nv003322kms`).
- **nvdriver** accepts complete records in shorter checksummed payloads and skips blocks with no complete
  record. A block over its record limit ends the scan in a 121-byte payload. In a shorter payload only that
  block is skipped.
- **Why** — A complete timing can fit in nine bytes with its block header. The declared block length also
  locates the next timing even when the first block contains no complete record.
- **Stock's likely reason** — The parser may expect full sections and treat an empty record list as the end.
- **Suspect it when** a mode appears only on nvdriver and its DisplayID payload is short or has an incomplete
  formula block before the mode.
- **Code** — `src/nvidia/src/nvkms/modes.rs` (`offer_displayid_modes`, comment `stock divergence SD-3857`).
- **Status** — Open.

### SD-4863: VALIDATE_MODE replies derive modeUsage statically, keep client-only sync enforcement, and emit concise infoString

- **Stock:** 580.178.04 `ValidateMode` (`nvkms-modepool.c:1630-1830`) populates `modeUsage` by mapping the hardware
  `NVC{3,5,6,9,A}73_DISP_CAPABILITIES` notifier at device init (`nvkms-evo3.c:6094`, `nvkms-evo4.c:1899`) and running
  RM IMP (`NVC372_CTRL_CMD_IS_MODE_POSSIBLE` via `nvConstructHwModeTimingsImpCheckEvo`), which can tighten per-layer
  formats or scaling bounds for bandwidth-constrained modes or expose SOC-only 3-plane planar YUV / precomp window
  scaling. `ValidateModeTimings` (`nvkms-modepool.c:1096-1499`) resolves `validSyncs` and enforces all resolved ranges
  (with an EDID self-contradiction waiver for `NvKmsModeSourceEdid` unless `OBEY_EDID_CONTRADICTIONS` is set), while
  `LogModeValidationBegin` / `LogModeValidationEnd` log per-check rejection messages plus DSC/viewport/IMP lines using
  32-bit `NV_U32_KHZ_TO_HZ` refresh rounding (`nv_mode_timings_utils.h:64`). `InfoStringPrepUserCommon` (`nvkms.c:1900-1927`)
  checks pointer-width round-trip and the 2048-byte cap, and `nvkms_ioctl_common` maps all internal `FALSE` results
  (including size/handle mismatches and kernel allocation failures) to `-EPERM`.
- **nvdriver:** `nvkms_fill_mode_usage()` derives discrete-GPU `modeUsage` (`NvKmsUsageBounds`) statically from
  `core_channel_class` (`0x917d`..`0x987d` EVO2, `0xc37d` Volta / `0` virtual, `>= 0xc57d` Turing..Blackwell dGPU)
  with 1x scaling bounds (`1024`), class `minScalerTaps`, and `maxUsageBoundPixelDepth[0..7]` filtering without mapping
  the display capabilities notifier or calling RM IMP. `nvkms_fill_valid_syncs()` resolves `reply.validSyncs` once
  before validation using stock priority and Rust EDID sync-limit extraction (`extract_edid_sync_limits` covering
  base DTDs, CTA-861 ordinary/Y420-only SVDs & DTDs with EDID 1.3 HF-EEODB extension-count override, VTB-EXT
  DTD/CVT3/ST, DisplayID 1.3 Type I & Tag `0x81` CTA, deferred DisplayID 2.0 Type VII & Tag `0x81` CTA with section
  checksum/zero-padding/error-stop validation and 128-entry overflow propagation, EDID 1.4 `0xF8` CVT3, base/`0xFA`
  Standard Timings, Established I/II/`0xF7` III, HDMI 1.4b VSDB extended VICs in wire order, and `0xFD`
  overrides — intentionally omitting CTA-861-H VFDB [tag 6], CTA-embedded DisplayID Type VII/VIII/X [ext tags
  34/35/42] and NVRDB [ext tag 8], DisplayID 1.3 Type II/III/IV/V [tags 0x04–0x06, 0x11] and VESA/CEA standard
  timing blocks [tags 0x07–0x08], DisplayID 2.0 Type VIII/IX/X [tags 0x23/0x24/0x2A], and inner payload validation
  of non-timing DisplayID 2.0 metadata blocks [tags 0x20–0x21, 0x25–0x2E, 0x7E]), while
  `nv_rs_modeset_check_mode_validation()` enforces only resolved validated client sync ranges (`CLIENT_BEFORE_EDID`, or
  `CLIENT_AFTER_EDID` when it wins priority) and defers enforcing `EDID` and `CONSERVATIVE_DEFAULTS`.
  `nvkms_format_mode_info_string()` formats the canonical 48-byte `NvModeTimings` wire struct with stock clock rounding
  and scan flags, but widens refresh rounding to 64-bit arithmetic so extreme `RRx1k` inputs near `UINT32_MAX` do not
  wrap, emits concise rejection reasons (plus stock's interlaced HDMI 3D rejection) instead of all per-check stock
  messages, and omits IMP/viewport/DSC detail lines. `nvkms_parse_info_string_req()` additionally rejects `u64` pointer+size wraparound at prep time (`-EPERM`),
  while pre-existing request-envelope validation (`nv_rs_nvkms_validate_mode*`), `copy_from_user`, and `kzalloc` return
  `-EINVAL` / `-EFAULT` / `-ENOMEM`.
- **Why:** Standalone `nvidia_rs_modeset` does not yet allocate `NVC*73_DISP_CAPABILITIES` or invoke RM IMP; enforcing
  conservative defaults on custom `VALIDATE_MODE` requests without a full EDID mode-pool matcher would reject
  high-resolution modes on monitors without a `0xFD` descriptor; widened 64-bit rounding and wraparound checks prevent
  integer overflow on untrusted user timings and pointers.
- **Stock's likely reason:** guess: IMP enforces per-head ISO/hub bandwidth limits for extreme modes, SOC displays
  advertise extra planar YUV and precomp scaler capabilities through the capabilities notifier, and stock's shared
  `nvKmsIoctl` boolean dispatch maps all internal failures uniformly to `-EPERM`.
- **Suspect it when:** a high-bandwidth mode passes `VALIDATE_MODE` with full dGPU `modeUsage` (e.g. 64-bit FP16) but
  later fails bandwidth/IMP checks at modeset, a custom mode outside EDID/conservative sync ranges is accepted when no
  client sync range won priority, a client matches exact stock rejection text or IMP/viewport lines in `pInfoString`,
  or a client distinguishes `-EINVAL`/`-EFAULT`/`-ENOMEM` from `-EPERM` on envelope/request-copy/OOM failures.
- **Code:** `kernel-open/nvidia-modeset/nvkms_mode_reply.h` (`nvkms_parse_info_string_req`, `nvkms_fill_mode_usage`,
  `nvkms_format_mode_info_string`, comment `stock divergence SD-4863`),
  `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nv_rs_modeset_check_mode_validation`,
  `nv_rs_modeset_validate_begin`, `nv_rs_modeset_validate_alloc_info`,
  `nv_rs_modeset_validate_mode_index`, `nv_rs_modeset_validate_mode`, comment `stock divergence SD-4863`),
  `src/nvidia/src/nvkms/modes.rs` (`extract_edid_sync_limits`).
- **Status:** open.

### SD-99: the surface of a vblank semaphore control is imported when the control is enabled
- **Stock:** `REGISTER_SURFACE` with `useFd` imports the RM object at registration (580.178.04 `nvkms-surface.c:506-526`); enabling a control only maps that surface for the CPU (`nvkms-vblank-sem-control.c:266-277`).
- **nvdriver:** registration keeps the exported `struct file`; `ENABLE_VBLANK_SEM_CONTROL` imports the object from it, without a temporary user fd, and maps it. Video memory is used only when a BAR1 mapping of it already exists.
- **Why:** most registered surfaces never get a control, and no new BAR1 space is taken for one that does.
- **Stock's likely reason:** guess: one import serves every later use of the surface.
- **Suspect it when:** `ENABLE_VBLANK_SEM_CONTROL` fails on a surface that was registered without an error.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (comment `stock divergence SD-99`).
- **Status:** open.

### SD-73: memory stays allocated while GSP-RM has not confirmed the free
- **Stock:** `FreeSurfaceEvoRm` ignores the status of `nvRmApiFree` for a surface's memory (580.178.04
  `src/nvidia-modeset/src/nvkms-surface.c:146`), and RM only asserts GSP-RM's answer before it deletes its own object
  (`clientFreeResource_IMPL`, `src/nvidia/src/libraries/resserv/src/rs_client.c:843-849`).
- **nvdriver:** if the free of a framebuffer's memory object or context DMA is not confirmed, the display module keeps
  the video memory it took with `nv_rs_modeset_vram_alloc`, or the system pages mapped for scanout. They are freed when
  the free of the display's RM client is confirmed, or GSP-RM was confirmed stopped. If the display module is unloaded
  before that, `nvidia_rs` takes them over and sends the client's free again when the display module next opens the GPU.
  Not covered: the video memory of a framebuffer that is an RM object (class `0x0040`, the usual case). `nvidia_rs`
  frees that before it asks GSP-RM.
- **Why:** the display may still read the memory through the object that was not freed. If it were used again, the
  screen would show another program's data.
- **Stock's likely reason:** guess: a refused free is a bug in stock's own object tracking, hence the assertion.
- **Suspect it when:** video memory stays in use after a framebuffer is gone, and the kernel log shows `kernel RM escape
  0x29` with a status for a display thread; or after the display session or a module unload, with `root RM FREE failed
  for client` or `scanout backing parked for client`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_retain_mem_entry`,
  `kms_release_retained_mem_list`), `kernel-open/nvidia/modeset_iface_exports.c` (`nv_rs_modeset_sysmem_park`).
- **Status:** open.

### SD-42: a CRC stop that did not complete is retried before the next capture
- **Stock:** `nvReadCRC32Evo` (580.178.04 `nvkms-evo.c:9399`) allocates a notifier per query, starts and stops the
  capture with one synchronous update each, and always frees the notifier. When an update's completion is lost,
  `EvoCheckNotifier` logs "Lost display notification" (`nvkms-dma.c:316`) and goes on as if it had completed. There
  is no retry.
- **nvdriver:** each head keeps one notifier buffer for all queries. A stop whose completion was not seen leaves the
  head marked, and the next query repeats the stop first. Until one is confirmed, no capture starts, the buffer is
  not cleared, and the query fails with `-ETIMEDOUT`. All waits of one query, retries included, share the 9 s that
  stock's three waits can take; past that an update counts as not completed.
- **Why:** an armed head writes an entry per frame without limit, so clearing or re-arming a buffer that may still
  be written corrupts the next result.
- **Stock's likely reason:** guess: a lost notification was treated as cosmetic, for a debug query.
- **Suspect it when:** CRC reads keep failing on one head after a single timeout. dmesg:
  `pending CRC stop still not FINISHED; not capturing`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_capture_crc32`).
- **Status:** open.

### SD-57: a head whose update did not complete in time counts as still on
- **Stock:** the heads-off update waits for the core notifier (`nvEvoUpdateAndKickOff` with `sync`). When the
  notification does not come within 3 s and the channel has read its methods, `EvoCheckNotifier` (620.85.02
  `nvkms-dma.c:191`) logs "Lost display notification", marks the notifier done and goes on. Every update that waits uses
  notifier 0.
- **nvdriver:** `kms_hw_detach_head_core` returns `-ETIMEDOUT` after 3 s. The head stays marked as pending and
  the disable or the new mode fails in nvidia-modeset. nvidia-drm only logs it: the program's commit still succeeds.
  After a lost notification the next update uses another notifier slot.
  The notification comes without an interrupt (`MODE_WRITE`; stock sends `MODE_WRITE_AWAKEN`), as the driver polls for it.
  This goes for every display core. On C9+ (Blackwell) the wait has not run on hardware yet; #3914 asks
  for a test.
- **Why:** freeing the channels of a head that is still on stalls GSP-RM. A late completion in a shared slot would pass
  for the next update's.
- **Stock's likely reason:** guess: a desktop that goes on after a lost notification is better than one that stops.
- **Suspect it when:** dmesg has `disable commit failed (-110)`, or `flip commit failed (-110)` for a new mode (a window
  channel that does not drain gives the same number). The monitor may already be off while the head counts as on.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_hw_detach_head_core`, `kms_core_update_sync`).
- **Status:** open.

### SD-1964c: OR pixel depth follows the surface at modeset time
- **Stock:** derives the output depth from the dpy colour attributes (`nvkms-modeset.c:1570`, `:2986`), independent of the framebuffer format.
- **nvdriver:** uses the surface depth at modeset; a later format-only flip keeps it, and the dither control with it. Stock
  changes dither at a modeset or a dpy attribute change only (`nvkms-modeset.c:2914`, `nvkms-attributes.c:242`), never for a flip.
- **Why:** a shortcut: the commit path does not use the dpy colour attributes, so it takes the depth from the surface.
- **Stock's likely reason:** guess: the depth belongs to the link and the monitor, not to what is shown.
- **Suspect it when:** colour banding or wrong depth after switching between 8- and 10-bit surfaces.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (commit path, "OR depth stays what the last modeset chose"); `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_crtc_atomic_check_kms` validates the new format only on a modeset).
- **Status:** open.

### SD-1964d: a console buffer in system memory is still shown before window class C97E
- **Stock:** `nv_drm_framebuffer_init` (`nvidia-drm-fb.c:167,236`, 620.85.02) creates no NVKMS surface
  (`pSurface = NULL`) when a plane's memory is not vidmem and the device has video memory. ADDFB2 still
  succeeds; the plane check (`nvidia-drm-crtc.c:1241`, cursor `:317`) returns -EINVAL on commit.
- **nvdriver:** the same for a client's system memory (`no_scanout`). But system memory that got a ContextDma when
  the driver allocated it passes the plane check: our forced-sysmem fbdev buffer, and a dumb buffer that fell back to
  system memory and is contiguous for the GPU. On an RTX 2080 (TU104, C57E) that ContextDma binds, and the display
  then refuses every window update that shows such a buffer (Xid 56, `CMDre 1 0x200 1 5 0x1d`): the console stays
  black, on master as well.
- **Why:** kept for the fbdev console fallback (SD-241), which needs another way on such cards.
- **Stock's likely reason (guess):** a pre-C9 ContextDma is base plus limit, so display cannot reach
  non-contiguous sysmem; stock does not try.
- **Suspect it when:** dmesg shows Xid 56 as above. `fb N memory cannot be scanned out` is not this entry: a client that
  rendered without a modifier (e.g. `kmscube -A` without `-m`; NVIDIA GBM places linear surfaces in PCI memory) fails on
  stock too.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_attach_sysmem_rm_handle`),
  `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_plane_atomic_check`).
- **Status:** open.

### SD-2334: a head that is set again is turned off first on every output
- **Stock:** a changed head is turned off in an update of its own only if it is incompatible with the new state
  (`IsProposedModeSetStateOneApiHeadIncompatible` and its caller, 620.85.02 `nvkms-modeset.c`): always on DisplayPort,
  and for HDMI FRL, two heads on one output, a changed head or output mapping, DDC partners or too few SORs. A plain
  HDMI or DVI head that only changes its mode gets the shutdown and the new mode in the same update.
- **nvdriver:** every head is turned off first, whatever its output, and the driver waits for it. For a mode change that
  DRM knows about, its commit helper calls the disable path. For one that only nvidia-modeset sees (a framebuffer that
  goes from 8 to 10 bit or back), `kms_hw_quiesce_heads_for_enable` does it.
- **Why:** one path for all outputs, the same one that a disable uses.
- **Stock's likely reason:** guess: one dark step less on outputs without link training.
- **Suspect it when:** an HDMI or DVI monitor stays dark longer at a mode change than with stock, or goes dark when a
  program switches between 8 and 10 bit.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_hw_quiesce_heads_for_enable`),
  `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_atomic_commit_tail`).
- **Status:** open.

### SD-4866: window surface validation accepts only the nine single-plane RGB formats advertised by DRM
- **Stock:** 580.178.04 `nvidia-drm-format.c:36-55,75` also maps ARGB1555/XRGB1555 and YUV formats (such as `YUYV` and `NV12`), and `nvkms-evo3.c:4178-4340,6191-6294,6711-6745` validates YUV formats per window class (C3 vs C5+) and semiplanar capability with YUV-specific fetch geometry and multi-plane pitch rules.
- **nvdriver:** `nvdisp_fourcc_to_hw_fmt()` maps only the nine single-plane RGB fourccs advertised in `nv_rs_primary_formats[]` (`RGB565`, `ARGB8888`, `XRGB8888`, `ABGR8888`, `XBGR8888`, `ABGR2101010`, `XBGR2101010`, `ABGR16161616F`, `XBGR16161616F`) and rejects all other fourccs — including `NV12`, `YUYV`, and 1555 — with `-EINVAL` before window programming.
- **Why:** `nvidia_rs_drm` currently registers only those nine single-plane RGB formats on its primary plane, and `nvidia_rs_modeset` does not yet program multi-plane ISO surface descriptors, chroma decimation geometry, or YUV CSC state. Rejecting unimplemented formats cleanly prevents emitting a fabricated RGB descriptor.
- **Stock's likely reason:** stock supports YUV direct scanout across multi-plane windows and 1555 legacy RGB surfaces.
- **Suspect it when:** a direct NVKMS commit or a future multi-plane DRM surface format (for example `NV12`, `YUYV`, or `ARGB1555`) returns `-EINVAL` from `kms_hw_commit_head()`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`nvdisp_fourcc_to_hw_fmt`, comment `stock divergence SD-4866`).
- **Status:** open.

### SD-4866b: implicit-modifier block-linear surfaces on locally allocated memory default to `log2GobsPerBlockY = 4` and caller pitch
- **Stock:** 580.178.04 `nvkms-kapi.c:1650-1660,1747,2258-2322` preserves `NvKmsKapiPrivSurfaceParams` on `ImportMemory`, leaves `pitchInBlocks = 0` on `AllocateMemory(BlockLinear)`, and always uses `memory->surfaceParams.blockLinear.{log2GobsPerBlock.y, pitchInBlocks}` when `explicit_layout` is false (so an implicit-modifier FB on locally allocated block-linear memory fails `planePitch == 0` in `nvkms-surface.c:211`).
- **nvdriver:** imported memory (`nv_rs_ioctl_gem_import_nvkms_memory`) stores `NvKmsKapiPrivSurfaceParams` (`layout`, `log2GobsPerBlock.y`, `pitchInBlocks`) and uses them for implicit-modifier resolution as stock does. Locally allocated `block_linear=1` memory without imported surface parameters (`has_surface_params == 0`) falls back to `log2_gobs_y = 4` (16 GOBs/block) and the caller's byte pitch.
- **Why:** keeps existing local-allocation callers that create a `block_linear=1` framebuffer without `DRM_MODE_FB_MODIFIERS` working while matching stock on imported NVKMS memory.
- **Stock's likely reason:** stock expects DRM clients allocating block-linear memory directly to supply an explicit `DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(...)` modifier and only carries implicit block-linear geometry on imported memory.
- **Suspect it when:** a locally allocated `block_linear=1` framebuffer created without explicit modifiers shows tiled corruption because its producer used a block height other than 16 GOBs (`h != 4`) or a block pitch differing from DRM's `pitches[0]`.
- **Code:** `kernel-open/nvidia-modeset/nv_rs_surface_valid.h` (`nv_rs_surface_resolve_layout`, comment `stock divergence SD-4866b`).
- **Status:** open.

### SD-4866c: foreign DMA-only direct commits rely on DRM registration bounds, and hardware cursor commits require `offsets[0] == 0`
- **Stock:** 580.178.04 `nvidia-drm-fb.c:158-251`, `nvkms-kapi.c:2387-2395`, and `nvkms-surface.c:200-310` register every scannable FB (including cursors) as an `NVSurfaceEvo` carrying each plane's `rmObjectSizeInBytes` and `offset`, and `EvoSetCursorImage` programs the cursor surface's offset (`nvkms-evo3.c:6560-6685`).
- **nvdriver:** `nv_rs_fb_create()` enforces 1 KiB offset alignment and full pitched extent (`height * effective_pitch <= size && offset <= size - extent`) against `obj->size` (and `sg_dma_len` for single-segment `SD-88` imports) at FB creation, and `kms_hw_commit_head()` re-validates full pitched extent whenever `commit->primary_mem != NULL`. A direct `kms_hw_commit_head()` carrying only `primary_dma_addr` without `primary_mem` has no backing-size field in `struct nv_rs_kms_head_commit` and relies on `nv_rs_fb_create()` having checked extent bounds. Because `kms_hw_push_cursor_core()` always programs the cursor allocation base without an offset word, `nv_rs_plane_atomic_check()` refuses hardware cursor FBs with `fb->offsets[0] != 0` with `-EINVAL`.
- **Why:** avoids expanding the cursor hardware commit ABI before non-zero cursor offsets are wired while preventing silent scanout of the wrong buffer offset when userspace supplies `offsets[0] != 0`.
- **Stock's likely reason:** stock passes both primary and cursor scanout through registered `NVSurfaceEvo` descriptors that carry per-plane offset and allocation size uniformly.
- **Suspect it when:** a client places a hardware cursor in a shared buffer at a non-zero 1 KiB-aligned `offsets[0]` and receives `-EINVAL` from atomic check, or an internal caller submits a raw `primary_dma_addr` commit bypassing `nv_rs_fb_create()`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_hw_commit_head`), `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_plane_atomic_check`), comment `stock divergence SD-4866c`.
- **Status:** open.

## DRM

### SD-5246: Non-GPL fallbacks in `nvidia_rs_modeset.c` and `nvidia_rs_drm.c` for DMA-BUF, `mmgrab`, `hrtimer`, `platform_device`, and `split_page`

- **Stock:** OGKM 580.178.04 (`kernel-open/nvidia-modeset/`, `kernel-open/nvidia-drm/`) builds with `MODULE_LICENSE("Dual MIT/GPL")` and links against `EXPORT_SYMBOL_GPL` `dma_buf_*`, `mmgrab`/`__mmdrop`, `hrtimer_*`, `platform_device_register_simple()`, `split_page()`, and `alloc_ordered_workqueue()`.
- **nvdriver:** Default `KBUILD_MODNAME` builds gate DMA-BUF, `mm_struct` refcount, sysfs, and SRCU hooks behind `-DNV_RS_GPL_DMABUF=1`, `-DNV_RS_GPL_MM_REF=1`, `-DNV_RS_GPL_SYSFS=1`, and `-DNV_RS_GPL_SRCU=1` (releasing `mm->pinned_vm` immediately when `mmgrab` is unavailable), use `timer_list` / `NV_RS_SYSTEM_PERCPU_WQ` delayed work for vblank/hotplug/fence callbacks, and fall back to order-0 pages when `split_page()` is unavailable.
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so `nvidia_rs_modeset.o` and `nvidia_rs_drm.o` import zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux exports these DRM/DMA-BUF/timer/mm helpers as `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Suspect it when:** Imported PRIME DMA-BUF CPU mmap, software-only DRM parent device registration, `RLIMIT_MEMLOCK` accounting across concurrent user-memory GEM imports, or high-order contiguous sysmem scanout differs on a default module build.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c`, `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`stock divergence SD-5246`).
- **Status:** open (opt-in via `-DNV_RS_GPL_DMABUF=1`, `-DNV_RS_GPL_MM_REF=1`, `-DNV_RS_GPL_SYSFS=1`, `-DNV_RS_GPL_SRCU=1` with a GPL-compatible module license; timer and order-0 fallbacks have no opt-in macro).

### SD-3323 — DRM framebuffer sizes include partial chroma samples and rows
- **Stock:** 580.178.04 `nvkms-surface.c`, `ValidatePlaneProperties` (lines 241–308)
  scales the byte count by the horizontal decimation factor, rounding up. For vertical
  decimation it clears the low height bit before dividing by the vertical factor.
- **nvdriver:** `nv_rs_fb_create` rounds the plane dimensions up before checking
  the pitch and storage. It still rejects heights below one complete chroma row.
- **Why:** Match `drm_format_info_plane_width` and `drm_format_info_plane_height`.
  DRM registration must account for the entire last sample and row, even when
  scanout uses a shorter source rectangle.
- **Stock's likely reason:** The comment in `nvkms-surface.c:288–290`
  says vertical decimation requires an even source fetch height.
- **Suspect it when:** A 65×33 P010 framebuffer needs 33 UV pairs (132 bytes)
  in each of 17 rows. With a 256-byte pitch and no offset the scannable plane
  needs 4352 bytes. A non-scanout import needs 4228 bytes through the last
  visible sample.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_fb_create`).
- **Status:** intentional for DRM allocation validation.

### SD-14: the 620 explicit-sync ioctls clean up after a failed fence and accept a missing one
- **Stock:** 620.73.04 `nvidia-drm-fence.c`. When `nv_drm_semsurf_export_to_syncobj_point_ioctl` cannot create the
  fence, it leaks the `dma_fence_chain` (`:1883-1910`) and calls `dma_fence_put` on the error pointer (`:1922-1924`).
  `nv_drm_syncobj_get_syncfd_ioctl` uses the fence of a successful `drm_syncobj_find_fence` without a NULL check
  (`:1965-1977`).
- **nvdriver:** frees the chain, does not touch the error pointer, and takes an already signaled fence for NULL.
  The checks run in stock's order.
- **Why:** a leak and two invalid accesses. In stock the fence fails only when memory runs out; here also when the
  waiter registration is refused, or an earlier signal of the same context failed. NULL comes from kernels without
  `b19926d4f3a6` (5.15.0, for example), for a point that is already signaled.
- **Stock's likely reason:** guess: an oversight.
- **Suspect it when:** not expected to matter.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_ioctl_semsurf_export_to_syncobj_point`,
  `nv_rs_ioctl_syncobj_get_syncfd`).
- **Status:** open.

### SD-181: a fence that waits for a semaphore ends with an error when the GPU's GSP-RM session ends
- **Stock:** a suspend keeps the semaphore surface and its waiters. When the surface goes, RM deletes the pending
  waiters and tells nobody (`semsurfDestruct_IMPL`, 580.178.04 `sem_surf.c:904-971`). The fence of nvidia-drm ends when
  its value is reached, else at its own timeout with `-ETIMEDOUT` (`nvidia-drm-fence.c:896`, `:762`).
- **nvdriver:** when the session ends while the display module has the GPU open, which is what a suspend does, each
  waiter with a kernel callback gets it: with status 0 if its value was reached, else with `NV_ERR_OPERATING_SYSTEM`,
  and `nvidia_rs_drm` signals the fence with `-ENODEV`. A waiter for which the callback ring has no room (more than
  1,000 waits were pending) stays: the normal poll completes it if its value is reached, else its fence ends by its own
  timeout and is not released. A value that is reached while the session ends, or only through a waiter in the other of
  the two tables, can count as not reached. So can one in the fast table that cannot be read at that moment, because the
  DMA mapping of its page on another GPU is being removed. In the other table the waiters of such a slot stay for the
  normal poll, and a fence whose value is not reached then either ends by its own timeout. When a GPU is removed,
  `nvidia_rs_drm` ends its fences itself, with `-ETIMEDOUT`.
- **Why:** the channels end with the session, so nothing raises the semaphore any more, and the fence could hold up a
  compositor for its whole timeout.
- **Stock's likely reason:** guess: its channels come back after a suspend and go on with their work.
- **Suspect it when:** a fence or a `sync_file` reports `-ENODEV` after a suspend.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`unpublish_fast_semsurf_gpu`, `end_rm_semsurf_callbacks`),
  `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_semsurf_rm_callback_ex`),
  `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_semsurf_waiter_fired`).
- **Status:** open.

### SD-95: another device's DMA-BUF attach fails for memory without system pages
- **Stock:** 580.178.04 `nvidia-drm-gem.c` sets no `.pin` in its GEM object functions, so another device's attach
  succeeds and `nv_drm_gem_prime_get_sg_table` fails when the importer maps the buffer.
- **nvdriver:** `nv_rs_gem_pin` refuses the attach. An import by the same device does not attach and still works.
- **Why:** i915 imports without mapping, so the failure otherwise comes from the importer's later GPU work.
- **Stock's likely reason:** none known.
- **Suspect it when:** another driver cannot import a video memory DMA-BUF that it never maps.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_gem_pin`).
- **Status:** open.

### SD-89: a head is detached with two updates, the window first
- **Stock:** `nvEvoDetachConnector` (580.178.04 `nvkms-evo.c:302-347`) turns the layers of the head off (`BlankHeadEvo`,
  `:255-300`) and detaches the head in one update. `nvEvoUpdateC3` (`nvkms-evo3.c:3121`) interlocks the channels with
  `SET_INTERLOCK_FLAGS` and `SET_WINDOW_INTERLOCK_FLAGS`, so both take effect together.
- **nvdriver:** turns the window off, waits until the armed surface is zero, and then sends the core update. If there
  is no room for the window-off, or it does not take effect in time, it logs a warning and tries to detach the head all
  the same. A core channel without room still refuses that: the head stays and the commit fails. The window is off then,
  unless its own channel had no room or the window-off was not confirmed. The first takeover of a firmware head
  (`ca_sst`) does not touch the window and takes its owner away instead, so that a failed takeover can show the
  firmware's picture again. The wait has to end before the core update. In a commit it runs with the commit lock held:
  no other head can flip meanwhile, normally for up to a frame. With a stuck window it takes roughly 40 to 100 ms per
  try if the channel does not read its methods, and roughly 100 to 350 ms if it reads them but the surface stays armed.
  The last close of the device (`kms_put_device_locked`) detaches the heads that use DSC or whose detach is still
  pending. It does so without that lock, because no commit can come any more.
- **Why:** nvdriver does not interlock window and core updates yet. The head has to go off in any case, because DRM
  frees the framebuffer after the disable.
- **Stock's likely reason:** guess: no dark frame between the two steps, and the core never sees an active head without
  its window.
- **Suspect it when:** the picture goes dark a frame before the monitor turns off, another monitor stutters while one is
  turned off or changes its mode, or dmesg has `window not off before the detach`. The channels keep their interlock
  words. nvdriver clears those of the core in updates that wait for the core notifier (up to class C77D), and does not
  write those of the window. A bit that the firmware left there makes the window wait for
  another channel and is one possible reason for the warning.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_hw_detach_window`, `kms_hw_detach_head_core`).
- **Status:** open.

### SD-3841: with `modeset=0` nvidia-drm still opens the KMS device, and goes on without it when that fails
- **Stock:** with `modeset=0`, `nv_drm_dev_load` returns before it allocates the NVKMS device (580.178.04
  `nvidia-drm-drv.c:684`), so the render node depends on no NVKMS state.
- **nvdriver:** opens the KMS device in both modes. If that fails with `modeset=0`, the DRM device is registered without
  one, provided that the GPU is bound and its removal has not begun.
- **Why:** the open came first and other code of the module uses the device. The failure path gives stock's result.
- **Stock's likely reason:** guess: without modesetting nothing in nvidia-drm needs NVKMS.
- **Suspect it when:** with `modeset=0` nvidia-drm loading starts the GPU or its display channels, or a dumb buffer fails
  with `-ENODEV`. dmesg after a failed open: `no KMS device for gpu_id=0x..`.
- **Code:** `kernel-open/nvidia-drm/nvidia_rs_drm.c` (`nv_rs_drm_register_gpu`),
  `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_query_bound_gpu`).
- **Status:** open.

## RM API objects

### SD-4961: `reconstruct_split_64` saturates high-32 subtraction instead of wrapping
- **Stock:** 580.178.04 `_semsurfGetValue` (`0x269700`) subtracts `1ULL << 32` using wrapping unsigned `NvU64` arithmetic when `(max_val & 0xffff_ffff) < lo`.
- **nvdriver:** `reconstruct_split_64` uses `saturating_sub(0x1_0000_0000)` so a stale/uninitialized `max_val < 2^32` with `lo > max_val` saturates to `lo`.
- **Why:** Prevents high-32 underflow to `0xffff_ffff_0000_0000 | lo`, which would spuriously satisfy pending waiters.
- **Stock's likely reason:** Guess: stock assumes `maxSubmitted` is always initialized `>= lo` before any read.
- **Suspect it when:** A split-32 semaphore surface with `maxSubmitted < 2^32` and `lo > maxSubmitted` reports `u64::from(lo)` instead of `0xffff_ffff_0000_0000 | lo`.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`reconstruct_split_64`, comment `stock divergence SD-4961`).
- **Status:** open.

### SD-244: VGPU_GET_VGPU_VERSION knows two releases, and its user range is always the host's
- **Stock:** `cliresCtrlCmdVgpuGetVgpuVersion_IMPL` (620.85.02 `client_resource.c:5509-5528`, 580.178.04
  `client_resource.c:4918-4937`, `0x137`) writes the host range of the build (`NV_VGPU_MIN/MAX_SUPPORTED_GRIDSW_VERSION_
  EXTERNAL_*`, `vgpu_version.h`: 0x12.1 to 0x1a.1 in 580.178.04, 0x1a.1 to 0x1f.1 in 620.85.02) and the user range of
  `KernelVgpuMgr`. That starts as the host range (`kvgpumgrConstruct_IMPL`, `kernel_vgpu_mgr.c:80-85`) and changes with
  `NV0000_CTRL_CMD_VGPU_SET_VGPU_VERSION` (`0x138`, NON_PRIVILEGED) or, on a vGPU host or guest, the
  `RMSetVGPUVersionMin/Max` registry keys (`vgpuInitRegistryOverWrite`, `objvgpu.c:226-253`).
- **nvdriver:** answers with the range of the release the caller is served (the version `0x101` reports: the
  negotiated one, else the driver's) when that is 580.178.04 or 620.85.02, both ranges the host's. For any other
  release (the 615.71.09, 620.73.04 and 621.73.03 profiles, or another `driver_version`) it answers `NOT_SUPPORTED`
  and leaves the buffer. `0x138` has no body (`NOT_SUPPORTED`), so the user range never changes.
- **Why:** the range is a constant of each release's source, read only for these two; another release's range would be
  a guess. A `0x138` that sets the range needs system-wide state nvdriver does not keep, and nvdriver runs no vGPU host
  or guest.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** `0x137` gives `0x56` under a profile other than 620.85.02, or a vGPU tool sets a version range
  with `0x138` and gets `0x56`.
- **Code:** `src/nvidia/src/rmapi/client.rs` (`vgpu_version`, `VGPU_VERSION_RANGES`,
  comment `stock divergence SD-244`).
- **Status:** open.

### SD-197: the SM issue throttle list is asked of GSP-RM at each query, and not answered with MIG on
- **Stock:** `kgraphicsLoadStaticInfo_KERNEL` (620.85.02 `kernel_graphics.c:1446-1468`) asks GSP-RM once per GR engine
  for `NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_SM_ISSUE_THROTTLE_CTRL` (`0x20800b05`) and keeps the list (none after
  NOT_SUPPORTED). `NV2080_CTRL_CMD_GR_GET_SM_ISSUE_THROTTLE_CTRL` (`0x2080123d`,
  `subdeviceCtrlCmdKGrGetSmIssueThrottleCtrl_IMPL`, `kernel_graphics.c:3468-3537`) reads the kept list: of the first
  GR engine, or with MIG on of the GR engine of the caller's GPU instance.
- **nvdriver:** the GA10x route sends `0x20800b05` (16,352 bytes) to GSP-RM at each `0x2080123d` and reads the first
  GR engine's list from the reply. With MIG on it sends `0x2080123d` itself to GSP-RM, which has no KernelGraphics.
- **Why:** the list does not change while GSP-RM runs, so the answers are the same; asking at the query keeps the
  boot sequence as it is. The GPU instance of a MIG caller is not known on this route.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a trace shows a 16 KiB internal control for each SM issue throttle query, or a MIG client gets
  INVALID_STATE (`0x40`) from `0x2080123d`.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`sm_issue_throttle_ctrl`, comment `stock divergence SD-197`),
  `src/nvidia/src/rmapi/providers/kernel_graphics.rs`.
- **Status:** open.

### SD-204: GPU_GET_VIDEO_LINKS is refused with two or more attached GPUs
- **Stock:** `cliresCtrlCmdGpuGetVideoLinks_IMPL` (620.85.02 `client_resource_sli.c:44-53`, `0x219`) is
  `gpumgrGetSliLinks` (`gpu_mgr_sli.c:497-586`; 580.178.04 `gpu_mgr_sli.c:496`, the same code). It sets all 1152
  bytes to `NV0000_CTRL_GPU_INVALID_ID` and returns OK with fewer than two attached GPUs. With two or more it writes a
  row per attached GPU (its `gpuId`, then the ids of its peers) from `gpuSliLinkRoute`, which `RmInitScalability`
  (`sli.c:268`) fills at attach for NVLink P2P peers (`gpuDetectNvlinkLinkFromGpus_GP100`,
  `kern_gpu_gp100.c:213-306`; open RM has no video-bridge detection).
- **nvdriver:** answers the first case as stock. With two or more attached GPUs it answers `NOT_SUPPORTED` and leaves
  the buffer, as it did for every case before.
- **Why:** nvdriver keeps no SLI link routes, and its NVLink link records are filled on the pre-GSP path only, so it
  cannot tell which rows have peers. Rows without peers would claim that no NVLink bridge exists.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a tool on a host with two or more GPUs gets `0x56` from `0x219`, or SLI or NVLink bridge
  information is missing in a display or monitoring tool there.
- **Code:** `src/nvidia/src/rmapi/client.rs` (`video_links`, comment `stock divergence SD-204`).
- **Status:** open.

### SD-113: the ECC state of a GV100 can come from bit 0 of `0x9a050c`, and UVM is told that ECC is on
- **Stock:** takes the ECC state from FECS register `0x409660`: bit 16 for the FBPA and 15 for L2 (`_nv031834rm`). A
  graphics unit is on with its own bit (12, 13, 14 and 17: `_nv033918rm`, `_nv033911rm`, `_nv033914rm`, `_nv033905rm`)
  or with its override byte, which `_nv044618rm` sets for all four once bit 15 or 16 is set and the checks pass: a VBIOS
  gate that is missing or open and, with bit 16 set, bit 4 of `0x9a050c` (`_nv044317rm`). `0x20800133` answers from the
  `EEN` object and a VBIOS bit (`_nv057868rm`). `0x20800157` (`_nv057879rm`) tests that bit first, then asks the same
  function for `EEN` (`_nv037256rm`), and every error becomes NOT_SUPPORTED. UVM is told ECC is on only if
  `0x2080012f` shows a supported unit and all of those enabled (`_nv046795rm`). No stock test of bit 0 of `0x9a050c` was
  found. `0x20800133` is NOT_SUPPORTED without `EEN`. On a virtual GPU (`_nv057869rm`) it is NOT_SUPPORTED, or the ECC
  state set for the guest and 1.
- **nvdriver:** on GP102 (`0x130:2`, Tesla P40 / GTX 1080 Ti), `ecc_control_register()` and
  `read_gp102_ecc_units` read `0x9a0470` bit 0 (`_nv044321rm`, `0x493050..0x49309c`) alongside
  `0x9a050c` bit 4 (`_nv044317rm`) and the VBIOS gate, because live GP102 silicon leaves bit 0 of
  `0x9a050c` set (`0x1011`) while `0x9a0470` bit 0 is clear (`0x20000020`) with ECC off. If the
  secondary `0x9a050c` or PROM read fails after a validated `0x9a0470` flip (or on first activation),
  `gv100_ecc_units` is cleared to `None` and `0x2080012f` falls back to `0x9a0470` bit 0 (matching
  GV100's fallback above), while `disable_ecc=1` suppresses `0x2080012f` via `ecc_report_disabled`
  without masking hardware `ecc_enabled` for retired-page selection. On GV100,
  only `0x2080012f` and, for units 8 and 9, `0x2080b402` use `0x409660`:
  all six units on if all six bits are set and those checks pass, or
  all off if none is set, the gate is open and `EEN` is valid. `EEN` is put together from its blocks like `IMG` and
  `OBD` (SD-104), so with overlapping blocks the answer can be OK with ECC off where stock says NOT_SUPPORTED, or the
  reverse. In every other state, after a failed read, with all ones or `0xbadxxxxx` in the word that holds the gate, and
  with `disable_ecc=1` (which skips these register and gate reads, but not that of `EEN`), the stored bit 0 of
  `0x9a050c` decides for all six together: on, or NOT_SUPPORTED. Stock then shows, with some bits set, a state for each
  unit; with all set but bit 4 clear, units 3 to 6 on and 0 and 1 zero; with a unit on but the gate closed,
  NOT_SUPPORTED, as with none on and no open gate or valid `EEN`. The retired pages and the ECC counters
  always use bit 0, except `0x2080b402` on a physical GV100: it refuses L2 and DRAM (units 8 and 9) while `0x2080012f`
  shows no unit on, where stock refuses each of the two by its own unit there (`_nv044862rm`). The places it accepts are
  stock's, but the counts behind them were read before the call: GPCs and TPCs from the fuses, where stock reads
  `0x120078` and `0x2608` of each GPC, and L2 slices from `0x14058c`, where it reads `0x140480` of each LTC. If the L2
  and FBPA counts could not be read, those of a full GV100 are used. Stock tests ECC in
  neither `0x2080b400` nor `0xc3e10101`. UVM is always told that ECC is on, except with `disable_ecc=1`. The
  parameter also clears the stored bit 0 at the first open, after activation. A later activation (system resume, runtime
  resume with `rtd3_enable`, open after a PCIe error) stores it as read; then only UVM is told off.
  `0x20800133` answers as stock on GV100 and on a Pascal board with a mounted InfoROM (Pascal: static reading only).
  Overlapping `EEN` blocks can change this answer too. A failed read, all ones or `0xbadxxxxx` in the word of either
  VBIOS byte (gate or default mode), and on GV100 a full InfoROM slot table also give NOT_SUPPORTED. A successful
  GSP-RM reply goes directly to the caller. Only the local fallback uses bit 0 for both words before
  activation (`runtime_engines=0`), with `disable_ecc=1`, on a virtual GPU, on a Pascal board without a mounted InfoROM
  (no free slot, or a state that the mount refuses and stock may accept, SD-97) and on every other chip.
  Where `0x20800133` uses bit 0, `0x20800157` is NOT_SUPPORTED if the VBIOS gate was taken as closed, else OK. If only
  the read of the gate byte fails, it gives 0, so the gate counts as closed, also for `0x2080012f`. On all other boards
  without GSP-RM `0x20800157` has the status of `0x20800133`, but it stays OK when only the read of the default mode
  fails. GSP-RM's NOT_SUPPORTED for it is final.
- **Why:** the scrub-done byte of a mixed state depends on the hardware scrub, which is not modelled, and no mixed state
  was ever recorded. On 2026-12-24 three GV100 had ECC off, every unit off and bit 0 set. With two switched to ECC on,
  bit 0 stayed set, and stock's `0x20800133` gave 1, 0 on one and 1, 1 on the other, where the VBIOS bit is set. No
  registry key in stock's handler for physical GPUs stands for `disable_ecc=1`.
- **Stock's likely reason:** not known.
- **Suspect it when:** `nvidia-smi` shows another ECC mode than stock on a GV100 or Pascal board, or N/A for the current
  and the pending mode (NVML fails the whole call when `0x20800133` fails), or ECC counters while the mode is Disabled,
  or N/A for the L2 or DRAM counts while that unit is on, or `0x2080b402` takes or refuses another GPC, TPC, LTC, slice
  or FBPA than stock, or UVM checks for ECC errors on a GV100 with ECC off.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`CMD_GPU_ECC_STATUS`, `CMD_GPU_QUERY_ECC_CONFIGURATION`,
  `CMD_GPU_QUERY_INFOROM_ECC_SUPPORT`, `CMD_ECC_GET_DETAILED_ERROR_COUNTS`), `src/nvidia/src/rmapi/nvml_ctrl.rs`
  (`read_gv100_ecc_units`, `read_gp102_ecc_units`, `read_ecc_modes`), `src/nvidia/kernel/rmapi_node.rs`
  (`finish_runtime_activation`, `activate_legacy_runtime`, `refresh_ecc_modes`),
  `src/nvidia/kernel/uvm_interface_ffi.rs` (`register_live_gv100`).
- **Status:** open.

### SD-159: stock crashes on `0x2080b402` for units 32 to 35 without an Nvlink object, nvdriver answers

- **Stock:** 580.178.04, `_nv057610rm`. For units 32 to 35 it loads the Nvlink object from `GPU+0x2328` and calls the
  handler at `+0x778` of it, without a test for NULL (`0x5fb07c`). With the object, GV100's handler only returns
  NOT_SUPPORTED (`_nv047234rm`). Units 36 and up get INVALID_ARGUMENT (`0x5fb0c0`), and the object is not used.
  - Observed once, on 2026-12-24, on one Tesla V100 in a disposable VFIO guest: unit 32, location 0, sublocation 0 made
    the guest kernel fault with a NULL read at `0x778`, in `_nv057610rm+0xec`. Units 33 to 39 were not reached.
  - Observed on two Quadro GV100: no fault, NOT_SUPPORTED for units 32 to 35 and INVALID_ARGUMENT for 36 to 39.
  - Static reading only, each point by at least two readers: the missing test, the range of units, and that a board gets
    or loses the object at run time. When its constructor (`_nv047197rm`) returns NOT_SUPPORTED, `_nv030244rm` deletes
    the object, leaves NULL and goes on (`0x5d34ff`). Why that Tesla has no object was not established.
- **nvdriver:** a physical GV100 gives the two answers of the Quadro boards, with or without NVLink (seen on all three
  cards). For these units the handler looks at nothing but the unit. On other chips and on a virtual GPU the local
  handler does not check the unit and answers OK with counts of 0.
- **Why:** the answer does not depend on NVLink, and a fault is not an answer to copy.
- **Stock's likely reason:** guess: an oversight. Other handlers that use this object test it and return NOT_SUPPORTED
  (`_nv058626rm`).
- **Suspect it when:** a comparison of the ECC counts with stock ends in a kernel fault in `_nv057610rm`, or the stock
  side has no answers from unit 32 on.
- **Rule for comparisons:** send units 32 to 35 to stock only in a disposable guest, unless stock has already answered
  them on that same board with the same settings. Where stock is loaded on the host, the query panics the machine if
  `kernel.panic_on_oops=1`. Without that setting the driver's locks can stay held, and later opens can hang.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`gv100_ecc_place`).
- **Status:** open, to stay.

### SD-126: an unreadable NVDEC capability register or failed VBIOS read is an error

- **Stock:** 580.178.04 builds the table of `NVDEC_GET_CAPS_V2` (`0x801c02`) once, at its first start of the decoder
  (`_nv018405rm`). Bytes 1 to 3 come from `OBJVBIOS+0x1690/0x1691/0x1694/0x1695` (`_nv037435rm`: BIT `'B'` v2 flags
  and, on Pascal `_nv031120rm` / GV100 `_nv031121rm`, `0x22408` bits 28 and 30; fuse ids `0xff000090`/`0x99..=0x9c`
  exist only on Turing and later). It stores the codec register word as it is: `0xbadf1201` on a GTX 750 Ti whose
  decoder was still held in reset.
- **nvdriver:** reads the fuses, the `0x22408` strap (Pascal/GV100), and the decoder register for each request. It uses
  the VBIOS BIT `'B'` v2 flags cached at activation (and retried only in the attach-time PROM retry, not per request).
  A PRI fault word (`0xbadXXXXX` or all ones), an unrecovered VBIOS PROM read failure, or no running engine gives
  `NOT_SUPPORTED`. nvdriver does not release the decoder of a GM107 from reset, so this can be the only answer there.
- **Why:** the low bits of a PRI fault word look like codecs, and partial VBIOS flags after a failed PROM read should
  not be reported as capabilities.
- **Stock's likely reason:** guess: its next start of the decoder builds the table from good reads.
- **Suspect it when:** `cuvidGetDecoderCaps` fails on a board whose decoder is held in reset or whose PROM read failed.
- **Code:** `src/nvidia/src/rmapi/providers/nvdec_caps.rs` (comment `stock divergence SD-126`).
- **Status:** open.

### SD-5158: GP104 NVDEC `alloc_channel` verifies `FALCON_MAILBOX0` scrub completion and retains `scrubbing_in_progress` on error

- **Stock:** 580.178.04 `_nv046466rm` (`bspAlloc_GM200`, `OBJBSP` HAL `0x1f`) waits for `CPUCTL.HALTED` via `_nv028782rm`
  when `scrubbingInProgress` is set, does not re-check `FALCON_MAILBOX0` (`0x8_4040`) for `0xfeed_0001`
  (`SCRUB_MAILBOX_COMPLETE`) after halt, and does not keep `scrubbingInProgress` latched on a scrub-wait failure.
- **nvdriver:** `Gp104NvdecEngine::alloc_channel` calls `wait_for_halt` and then checks `check_scrub_mailbox`
  (`FALCON_MAILBOX0 == 0xfeed_0001`), propagating timeout, PRI-fault, or non-complete mailbox errors while retaining
  `scrubbing_in_progress = true` so later allocations cannot bypass scrub completion.
- **Why:** Prevents starting NVDEC LS microcode or admitting `0xc2b0` channels over a VPR scrubber that timed out,
  faulted, or reported an unexpected status.
- **Stock's likely reason:** Guess: stock assumes the synchronous HS VPR scrubber always terminates cleanly once
  `CPUCTL.HALTED` is observed.
- **Suspect it when:** First `0xc2b0` channel allocation on GP104 returns `TIMEOUT` or `INVALID_STATE` while
  `is_scrubbing_in_progress()` remains `true` after a stalled or failed VPR scrub.
- **Code:** `src/nvidia/src/gpu/nvdec_gp104.rs` (`Gp104NvdecEngine::alloc_channel`, comment `stock divergence SD-5158`).
- **Status:** open.

### SD-5158b: GP104 NVDEC `alloc_channel` re-verifies `FALCON_SCTL.LSMODE` and rejects active `FALCON_DMACTL` scrubbing

- **Stock:** 580.178.04 `_nv046466rm` trusts its in-memory ACR bootstrap flag without re-reading `FALCON_SCTL`
  (`0x8_4240` bit 2 `LSMODE`) or rejecting active IMEM/DMEM scrubbing bits (`FALCON_DMACTL` `0x8_410c` bits `[2:1]`)
  before enabling `ITFEN` and starting the Falcon.
- **nvdriver:** `Gp104NvdecEngine::alloc_channel` verifies `FALCON_SCTL & LSMODE != 0` (`verify_ls_mode`) after ACR
  bootstrap and on subsequent loads when `ls_mode` is enabled, and rejects `FALCON_DMACTL & 0x6 != 0` (or PRI faults)
  with `INVALID_STATE` before touching `ITFEN` or starting the Falcon.
- **Why:** Fails closed if WPR1/ACR LS state was lost across a reset/teardown or if Falcon memory scrubbing is still
  in flight, instead of starting microcode with invalid security or memory state.
- **Stock's likely reason:** Guess: stock relies on centralized ACR state-machine invariants and earlier engine reset
  completion waits to guarantee LS mode and scrubbing completion.
- **Suspect it when:** `alloc_channel` returns `INVALID_STATE` before `ITFEN` enable when `FALCON_SCTL.LSMODE` is clear
  or `FALCON_DMACTL` scrubbing bits `[2:1]` remain set.
- **Code:** `src/nvidia/src/gpu/nvdec_gp104.rs` (`verify_ls_mode`, `Gp104NvdecEngine::alloc_channel`, comment
  `stock divergence SD-5158b`).
- **Status:** open.

### SD-5158c: GP104 NVDEC rolls back `ITFEN` and `DMACTL_REQUIRE_CTX` on startup failure and retries pending rollback on `unload`

- **Stock:** 580.178.04 `_nv046466rm` enables `FALCON_ITFEN` (`CTXEN | MTHDEN`) and clears `FALCON_DMACTL.REQUIRE_CTX`
  before starting the Falcon without restoring either register if startup/readiness fails or tracking deferred rollback
  state for `_nv046470rm` (`bspStateUnload_GM200`).
- **nvdriver:** On `start_and_wait_ready` failure, `Gp104NvdecEngine::alloc_channel` restores `DMACTL_REQUIRE_CTX` and
  the prior `ITFEN` ready bits; if either rollback fails, it latches `pending_dmactl_restore` / `pending_itfen_restore`
  and retries them in `unload` (or clears them on a later successful load).
- **Why:** Avoids leaving NVDEC's host interface enabled or `REQUIRE_CTX` cleared after a failed bring-up, and ensures
  teardown cannot report clean completion while hardware rollback is still pending.
- **Stock's likely reason:** Guess: stock relies on GPU/engine teardown or subsequent reset paths to re-initialize
  Falcon control registers after a failed channel allocation.
- **Suspect it when:** `unload` performs extra `DMACTL`/`ITFEN` writes or returns an error while retrying pending
  rollback after a previous failed `alloc_channel`.
- **Code:** `src/nvidia/src/gpu/nvdec_gp104.rs` (`Gp104NvdecEngine::alloc_channel`, `Gp104NvdecEngine::unload`,
  comment `stock divergence SD-5158c`).
- **Status:** open.

### SD-5158d: GP104 NVDEC `unload` refuses active `0xc2b0` channels with `STATE_IN_USE`

- **Stock:** 580.178.04 `_nv046470rm` (`bspStateUnload_GM200`) unloads the engine without checking an active
  `alloc_count` gate, assuming higher-level RM teardown has already freed child channel objects.
- **nvdriver:** `Gp104NvdecEngine::unload` returns `Err(STATE_IN_USE)` immediately when `alloc_count != 0` without
  modifying `ITFEN`, `DMACTL`, or calling `acr_teardown`.
- **Why:** Prevents tearing down NVDEC's host interface or ACR LS state while `0xc2b0` channel allocations are still
  live in this standalone state machine.
- **Stock's likely reason:** Guess: stock's RM object hierarchy destroys child `0xc2b0` channel objects before invoking
  `OBJBSP` state unload.
- **Suspect it when:** `Gp104NvdecEngine::unload` returns `STATE_IN_USE` because an active `0xc2b0` channel has not yet
  been released with `free_channel`.
- **Code:** `src/nvidia/src/gpu/nvdec_gp104.rs` (`Gp104NvdecEngine::unload`, comment `stock divergence SD-5158d`).
- **Status:** open.

### SD-156: GV100 encoder and decoder utilisation is one plain 1 s sample
- **Stock:** `0x20802087` answers 0 % before its first sample. When the host reads the counters, it mixes each
  new value of a video counter with the last one: `(new + 2 * last) / 3` (`_nv050960rm`). With PMU samples the
  period is shorter (167 ms on a P40, run offline).
- **nvdriver:** the busy share of the last second, not mixed, with the period 1 s. Before the first sample, and with
  no engine running, `NOT_SUPPORTED`, so `nvidia-smi` prints N/A.
- **Why:** 0 % would say that the engines were measured and were idle.
- **Stock's likely reason:** guess: the mix keeps its clock policy steady; the same counters feed that policy.
- **Suspect it when:** the encoder or decoder utilisation of a V100 moves faster than with stock, or is N/A in the
  first moment after the driver starts.
- **Code:** `src/nvidia/src/gpu/pmu_pmgr.rs` (`peek_video_idle_counters`), `src/nvidia/src/rmapi/nvml_ctrl.rs`
  (`perf_video_engine_sample`).
- **Status:** open.

### SD-150: the ECC mode cannot be changed on a chip without GSP-RM
- **Stock:** `0x20800134` (`nvidia-smi -e`) takes 0 or 1 and puts a changed mode into the `EEN` object (`_nv057900rm`,
  `_nv037402rm`), which goes to the InfoROM flash (`_nv013827rm`). Other values give INVALID_ARGUMENT, and no `EEN`
  gives NOT_SUPPORTED.
- **nvdriver:** answers NOT_SUPPORTED, or INVALID_ARGUMENT for `0xffffffff`, and writes nothing. A chip with GSP-RM
  sends the request to GSP-RM instead.
- **Why:** nvdriver does not write the flash of the InfoROM.
- **Stock's likely reason:** not applicable: it has the feature.
- **Suspect it when:** `nvidia-smi -e 0` or `-e 1` fails with Not Supported. Stock can change the mode; nvdriver then
  follows it.
- **Code:** `src/nvidia/src/rmapi/ctrl_ext5.rs` (`gpu_0134`).
- **Status:** open.

### SD-66: a copied context DMA binds to the memory its handle names in the copy's client
- **Stock:** a context DMA can be copied (`ctxdmaCanCopy`), and the copy constructor of `ctxdmaConstruct`
  (`src/nvidia/src/kernel/mem_mgr/context_dma.c`, `RS_IS_COPY_CTOR`) takes the source's Memory object and its
  memory descriptor: the copy keeps naming the source client's memory, and depends on it.
- **nvdriver:** a copy made by `NV_ESC_RM_DUP_OBJECT` or by `NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECTS_FROM_FD` binds, at
  copy time (for an import batch, after the batch), to the memory object its `hMemory` handle names in the copy's own
  client, or to none. With none, a channel naming the copy as its error notifier gets no notifier, and a display DMA
  channel naming it as its push buffer is refused with `NV_ERR_INVALID_ARGUMENT`.
- **Why:** the notifier holds the memory's pages, and only the owning client's dependency walk frees the channels
  that use a memory object. A copy bound to another client's memory would keep its pages after that client frees it.
- **Stock's likely reason:** guess: stock's resource server tracks dependants across clients, so the source memory's
  free reaches the copy.
- **Suspect it when:** a program that received a context DMA by dup or fd import gets no error notifications (Vulkan
  `VK_ERROR_DEVICE_LOST` missing, or a hang where stock reports a fault), and the copying client has no memory object
  under the source's memory handle.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`GpuClasses::rebind_copied_context_dma`), `src/nvidia/src/rmapi/node.rs`
  (`dup_object`, `import_slot`, the import batch), `src/nvidia/kernel/gsp_route.rs` (`set_disp_channel_pushbuf`).
- **Status:** open.

### SD-4771: a display channel on an absent window with an unresolvable push buffer gets the push buffer's status
- **Stock:** `kdispSetPushBufferParamsToPhysical_IMPL` (`src/nvidia/src/kernel/gpu/disp/disp_channel.c:806-825`) asks
  for the channel number first. For a window or immediate-window instance below 32 that the board does not have,
  `kdispGetChannelNum_v03_00` (`arch/v03/kern_disp_0300.c:81-113`) gives `NV_ERR_NOT_SUPPORTED`, whatever
  `hObjectBuffer` names.
- **nvdriver:** on the GSP route the host does not know the board's window mask and checks the instance against all 32.
  When the push buffer of such a request cannot be resolved, the host refuses it and GSP-RM is not asked:
  `NV_ERR_OBJECT_NOT_FOUND` for a handle that names nothing, `NV_ERR_INVALID_OBJECT_HANDLE` for an object that is no
  context DMA, `NV_ERR_INVALID_ARGUMENT` for a context DMA whose memory is not found. With a context DMA and memory
  that pass the host's checks the request goes to GSP-RM, which answers for the window.
- **Why:** the handle has to be resolved on the host before anything is sent, and the host has no window mask there.
- **Stock's likely reason:** stock's host has the display's static info.
- **Suspect it when:** a program that probes for windows by allocating channels with a null push buffer handle reads
  another error than Not Supported for a window the board lacks.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`set_disp_channel_pushbuf`).
- **Status:** open.

### SD-5181 — PCIe P2P uses the Intel erratum device IDs and compares complete root-port addresses

- **Stock** [A] — 580.178.04 `_nv049874rm+0x313..+0x3ac` compares the PCI domain and bus of root ports
  with vendor `8086` and device IDs `0e02–0e0b`, `2f01–2f0b`, `3408–3411`, `3420–3421`,
  `3c02–3c0b` or `6f01–6f0b`. A mismatch sets both read/write capability statuses to
  `IOH_TOPOLOGY_NOT_SUPPORTED` (3). `_nv049075rm` obtains the root port by walking the hierarchy.
  At `_nv049874rm+0x29a`, `_nv014011rm` returns 1 when `ForceP2P` at `pBif+0x348` differs from
  `0xffffffff`, so the branch at `+0x2a4` bypasses the Intel topology check. `_nv019448rm` and
  `_nv058012rm` separately check switch and chipset allowlists, GPU products and passthrough mode.
- **nvdriver** — If either root port matches the device list, raw BAR PCIe peer access is blocked
  with capability status 3 unless both GPUs share the same known full root-port BDF. The rule covers
  a peer with no root-port ancestor and applies before `force_p2p` (default `0x11`). GPUs under
  the same switch share a root port. The PCIe path remains available to eligible GeForce, Quadro
  and VFIO passthrough GPUs.
- **Why** — On gpumax, `00:02.0` and `00:03.0` are separate `8086:6f08` root ports on domain 0,
  bus 0. The full comparison covers that path and applies the same protection to a mixed pair
  with one affected root port.
  We preserve peer access for eligible GPUs on physical and virtual switches.
- **Stock's likely reason**: Guess: the domain and bus identify separate I/O hubs, and the allowlists
  limit P2P to platform and product combinations NVIDIA validated.
- **Symptom** — A PCIe peer caps query for a guarded pair returns zero caps with status 3 for reads and
  writes. On gpumax, a cross-root-port peer DMA previously caused fatal AER Completion Timeout on
  `0000:00:03.0`. A same-switch query can still return `0x47`.
- **Code and status** — Active in `PciePort::blocks_cross_root_p2p` and `GpuTable::pcie_p2p_status`.

### SD-273: ThirdPartyP2P registration used to accept overlapping ranges on different handles
- **Stock:** 580.178.04 `third_party_p2p_ctrl.c` and `third_party_p2p.c` keep registrations by memory handle and in
  a tree of their virtual address ranges per ThirdPartyP2P object. Siblings on the same device can register
  the same memory handle and VA. Overlap within one owner gives INSERT_DUPLICATE_NAME
  (`src/nvidia/src/libraries/containers/btree/btree.c:403-421`).
- **nvdriver:** `0x503c0104` checks the device, backing, 64 KiB alignment, nonzero size, both sums and allocation
  bounds before checking duplicates. Each client stores its registrations in a separate slab. The memory
  handle links its registrations, and each ThirdPartyP2P object has a separate index sorted by inclusive last
  address. Unregister and owner destruction affect only that owner. Memory destruction removes all its
  registrations before the slot can be reused. The last removal drops the owner's index and, when the client
  has no other registrations, its range storage even if other clients are still active.
- **Why:** the old implementation discarded the range because `nv_rs_p2p_get_pages` takes a BAR1 offset. That
  interface is unchanged. A sorted vector permits binary search without adding a tree allocator. Under the
  RM API lock an update can still scan this client's owners or move later slot numbers in this owner's index.
  The shared client directory retains capacity for reuse. There is no fixed per-client registration quota.
- **Stock's likely reason (guess):** a lookup by virtual address needs to identify a unique registration.
- **Suspect it when:** two aliases can register overlapping ranges, adjacent ranges conflict, or a sibling
  registration hides a malformed request or prevents a valid registration.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`p2p_video_memory`), `src/nvidia/src/rmapi/memory.rs`
  (`Table::register_p2p_range`, `Table::end_p2p_registrations`).
- **Status:** **Closed** for per-owner handle and virtual range checks, including sibling registrations.

### SD-121: a scheduled channel stays on the runlist while its timeslice is written
- **Stock:** `0x0080170f` disables and preempts a scheduled channel, takes it off the runlist and unbinds it. Then it
  writes the word and does all of this in reverse (`_nv027720rm`). It stores the value in its software scheduler too.
- **nvdriver:** disables the channel and its group, preempts the group and writes only after a confirmed preempt. The
  channel stays bound and on the runlist. A runlist that cannot confirm a preempt (video engines on Maxwell)
  answers NOT_SUPPORTED (0x56), and nothing changes. Nothing else stores the value. After an
  error the channel runs again. Stock leaves it off, but its next group schedule enables every channel again
  (`_nv028267rm`); here a schedule of a group that runs does nothing.
- **Why:** a disabled channel after a confirmed preempt is off the GPU, which is what the write needs.
- **Stock's likely reason:** not known.
- **Suspect it when:** a program gets 0x56 for `0x0080170f` on a scheduled channel, or a new timeslice has no effect.
- **Code:** `src/nvidia/src/rmapi/channel.rs` (`set_channel_properties`). Chips without GSP-RM only.
- **Status:** open.

### SD-103: a channel's own GPFIFO schedule does part of what stock does
- **Stock:** `_nv019339rm` (internal control of 0xa06f0103) clears physical +0x3b0 (the delayed scheduling flag) for
  each parameter set except [1, 1, 1], and passes a list of one channel to `_nv028267rm`, with the skip and disable
  forms included. The disable forms do nothing to a channel that is not on the runlist, and answer OK.
- **nvdriver:** in a group that runs, the plain form [1, 0, 0] starts the one delayed channel. In a group that is not
  in use, the call schedules this channel and each member that is not delayed. Another delayed member stays out until
  its own schedule. The call also does this when the submission of a group schedule was not confirmed:
  that schedule is completed in the same submission, with the enable that a sibling still misses. The other forms start
  nothing in a group that is in use, and get the answer of the group schedule. Its checks come first: BUSY_RETRY for a
  group on runlist 0 while a GR reset is in flight, and INVALID_STATE when a member, also a delayed one, is a graphics
  channel in an external address space without its context binding. Then the answer is INVALID_ARGUMENT for [1, 1, 1],
  also for a group that runs, and OK for the rest. While a submission of the group is still to confirm, [1, 0, 1]
  submits the group's runlist again, and the forms that submit nothing get NOT_SUPPORTED. While a fault recovery of the
  group is not confirmed, no channel starts in it: the plain form and a group schedule answer OK and start nothing, and
  the allocation of a channel that would start at once answers BUSY_RETRY. A call that is refused or starts nothing
  before the first engine step keeps the flag, because the flag also records that the channel's free has no engine work
  to undo. A start that was tried clears it, also when the start fails, and the free then does the full stop. This
  includes a start that failed at a step for another member: the client asked for this channel's start, so the next
  group schedule can start it, as in stock after the call.
- **Why:** the partial work of the skip forms was not traced. One group schedule at a time keeps one retry state.
- **Stock's likely reason:** guess: bSkipSubmit and bSkipEnable let a client split one start into steps.
- **Suspect it when:** a client that sets NVOS04 flags bit 6 uses a skip form and its channel does not run, a disable
  form does not end the delay, a sibling runs before its own schedule, or a schedule after a fault answers OK and the
  channel does not run.
- **Code:** `src/nvidia/src/rmapi/channel.rs` (`Table::channel_schedule`, comment `stock divergence SD-103`).
- **Status:** open.

### SD-115: share policies are evaluated as if MIG were off, and a kernel destination's token by its process alone
- **Stock:** the share callback of a GpuResource (`gpuresShareCallback_IMPL`, gpu_resource.c:182-283) checks a
  RS_SHARE_TYPE_SMC_PARTITION policy with MIG in use against the GPU instances of the source's and the destination's
  devices. This includes the REQUIRE in the server's internal list (sharing.c:355-363), which then keeps a dup across
  instances from every user client. An RS_SHARE_TYPE_OS_SECURITY_TOKEN policy with a kernel destination compares the
  source token with the current task's (`cliresShareCallback_IMPL`, client_resource.c:187-216): its effective uid or its
  process.
- **nvdriver:** the resource server does not know whether MIG is in use. It evaluates SMC_PARTITION as stock does with
  MIG off: a REQUIRE is met and any other SMC_PARTITION policy is a GPU one. A kernel destination (the UVM bridge, the
  DRM fence import, modeset's requester check) is matched by the calling process only, because the check has no
  effective uid of the caller.
- **Why:** MIG partitions are managed in GSP-RM, and the share check runs without a view of them. The euid is taken
  once, when a client is created (`OsMemory::current_euid`), not at each check.
- **Stock's likely reason:** not applicable (the behaviour is stock's; nvdriver lacks the state).
- **Suspect it when:** with MIG enabled, a dup between clients of different GPU instances succeeds. Or a kernel-side
  user of an object shared by token, from another process of the same user, is refused.
- **Code:** `src/nvidia/src/rmapi/server.rs` (`Server::share_callback`, comment `stock divergence SD-115`).
- **Status:** open.

### SD-117: the class lists of GM107, GP100, GP102, GP106, GP107 and GP108 differ from stock
- **Stock:** lists `0xa0e0` and `0xa0e1` on these chips, and `0xc0e1` on GP102 too (`_nv030504rm`, `_nv030505rm`,
  `_nv030506rm`), and `0xa0e0`, `0xa0e1`, `0xc0e0` and `0xc0e1` on GP100 (recorded on two Tesla P100). `0xc3e0` and
  `0xc3e1` are only in the tables of later chips. GM107 has none of these six (`_nv030499rm`). It lists the channel
  classes `0xa06f` and `0xa16f`, and with a display `0x9470`, `0x9471`, `0x947d`, `0x917a`, `0x917b`, `0x917e` and
  `0x927c`.
- **nvdriver:** GP106, GP107 and GP108 list `0xc3e0` and `0xc3e1` in the places of `0xa0e0` and `0xa0e1`. GP102 leaves
  out `0xa0e0` and `0xa0e1`, so of these six it lists `0xc0e1` only. GP100 leaves out `0xc0e0` only, so of these six it
  lists the same three as GP104.
  All other classes in the list are those of stock; for a GP100 with a display engine the display
  classes are not known, and it lists GV100's. `0xa083` is not listed either: stock's PreInit
  deletes it on boards without virtual heads (`_nv030928rm`). GP104 has the stock list, also for these classes. GM107 lists
  `0xc3e0` and `0xc3e1` too, `0xb06f` as the only channel class, and of the display classes only `0x73`. A Tesla M10 lists `0xa083`,
  as stock does.
- **Why:** NVML picks its ECC code from the class list and takes the first of `0xc3e0`/`0xc3e1`, `0xc0e0`/`0xc0e1` and
  `0xa0e0`/`0xa0e1` that it finds (580.178.04 `libnvidia-ml.so`, disassembly). Our allocator accepts only the first pair,
  and `0xc0e1` alone of the second. That is enough for the DRAM counts of a GP100 or GP102: `0xc0e10101` has those since
  the driver loaded, and `0xc0e10105` those of the life of the card, from the InfoROM. With `0xc0e1` NVML does not use
  `0xa0e0`/`0xa0e1`, and it shows `N/A` where `0xc0e0` is not listed, as with stock on a GP102. The replies that NVML
  asks for with the first pair have only the counts since the driver loaded. `0xc0e10105` has the InfoROM counts as they
  were read, without the errors since then: nothing writes the InfoROM, so the aggregate rows do not rise with them.
  After these NVML takes `0x90e0`/`0x90e1`, which stock GM107 has; ours accepts them, but not their counter controls.
  CUDA takes the channel class from the list, and our allocator has no `0xa06f` or `0xa16f`. The display classes would
  be accepted without display hardware behind them.
- **Stock's likely reason:** not applicable: its allocator has the classes that it lists.
- **Suspect it when:** a client that knows only the Pascal ECC classes finds none on these chips, ECC counters on GP104
  are missing where another GP10x shows them, `nvidia-smi -q -d ECC` on a GP100 has no register file count, the
  aggregate DRAM counts of a GP102 are `N/A` (InfoROM `ECC` object not read) or lower than the volatile ones, or a client
  finds no display or no known channel class on a GM107.
- **Code:** `src/nvidia/src/rmapi/providers/class_db.rs` (`listed_ecc_class`, `map_class_for_arch`),
  `src/nvidia/src/rmapi/gpu.rs` (`lists_displayless_class`).
- **Status:** open, until the allocator has the stock classes.

### SD-253: `GPU_GET_PIDS` suppresses duplicate PIDs in the caller's namespace

- **Stock:** `gpuGetProcWithObject_IMPL` (580.178.04 `gpu_rmapi.c:699`, the same in 620.73.04) checks the
  client's global `ProcID` against the PIDs already returned in the caller's namespace. A caller in another
  namespace can get a process twice or miss one.
- **nvdriver:** translates each matching process into the caller's namespace before checking for duplicates.
  Invisible processes are omitted and each visible PID is listed once.
- **Why:** the response contains the translated PIDs, so the duplicate check uses those same values.
- **Stock's likely reason:** unknown. The R580 source does not explain why it compares PIDs across namespaces.
- **Suspect it when:** the process list differs from stock inside a PID namespace.
- **No longer different:** both paths visit matching clients in allocation order, including after client or
  object slot reuse. Both stop at 950 PIDs (`GET_PIDS_MAX`). For `MPS_COMPUTE` a client needs the root-child
  MPS object and a device on the GPU. A subdevice is unnecessary for that client.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`get_pids`), `src/nvidia/src/rmapi/node.rs` (`CMD_GET_PIDS`)
  and `src/nvidia/src/rmapi/server.rs` (`finish_pid_query`).
- **Status:** open for namespace duplicate handling.

### SD-4856: a memory mapper's queue is zeroed and counted against a RAM budget

- **Stock:** `memmapperConstruct_IMPL` and `memmapperCtrlCmdResizeQueue_IMPL` (580.178.04 `mem_mapper.c:381-385`,
  `:616-650`) allocate `maxQueueSize` operations with `portMemAllocNonPaged` and answer `NV_ERR_NO_MEMORY` when that
  allocation fails. The memory is not cleared and no total is kept.
- **nvdriver:** the queue is allocated with `kvzalloc`, so it is cleared, under the RM API lock. A queue of more than
  `INT_MAX` bytes is refused, kernel modeset's too. The queues of all clients but kernel modeset together may take a
  quarter of the UVM RAM budget (an eighth of RAM) less 64 bytes, and those of one uid a quarter of that quarter; a
  request past either answers `NV_ERR_NO_MEMORY`. A resize is counted at its new size and its old queue is not
  counted, but both exist until the queued operations are moved. A table of 2,048 mappers holds the mappers, with
  the same per-uid rule on its entries.
- **Why:** `maxQueueSize` is a number from user space, and the allocation is kernel memory that stays for the life
  of the object.
- **Stock's likely reason:** (guess) it leaves the limit to the kernel allocator and the caller's privileges.
- **Suspect it when:** creating a mapper or `NV00FE_CTRL_CMD_RESIZE_QUEUE` fails with `NV_ERR_NO_MEMORY` on a host
  with free memory, for one user with many sparse resources or on a host with little RAM; or a very large resize
  holds the RM API lock for the time the clearing takes.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`mm_resize_ring`, `reserve_mem_mapper_slot`).
- **Status:** open.

### SD-4347: a memory-mapper submit reaching the poll branch polls all active mappers and fast semaphore waiters when any fast waiter is registered

- **Stock:** 580.178.04 `src/nvidia/src/kernel/gpu/mem_mgr/mem_mapper.c:500-521,540-545,604-612` registers a
  semaphore callback only when a submit actually waits on an unsignaled fence and schedules work for the
  submitting mapper only when its own queue becomes non-empty; a zero-operation submit on an idle mapper does
  neither.
- **nvdriver:** when `handle_mem_mapper_ctrl` (`0x00fe0101`) reaches its post-submit poll branch (after
  early returns such as a latched mapper failure), it enters `poll_semsurf_waiters_and_queue(..., None, ...)`
  not only when the submit signaled or queued work, but also when `FAST_SEMSURF_WAITER_COUNT != 0` anywhere in
  the driver. That unfiltered call first pumps all eligible memory-mapper queues across the node, then polls
  semaphore-surface waiters (re-scanning fast waiters on silent RM value writes) and rearms monitored-fence
  thresholds, and schedules a delayed retry (`nv_rs_rmapi_engine_events_later`) only when work still requires
  another pass (pending mapper queues, RM waiters, deferred KCBs, or fast waiters needing threshold
  restoration or retry — not merely because an interrupt-armed fast waiter exists).
- **Why:** an already-completed wait in a memory-mapper submit can have raised a monitored fence threshold for
  RM's own waiters alone without leaving work queued on that mapper; polling on submit restores the threshold
  for fast waiters even when the submit neither signaled nor queued anything.
- **Stock's likely reason:** guess: stock tracks semaphore-surface listeners on the semaphore surface itself and
  does not separate a fast-waiter threshold path from RM's own waiter registration.
- **Suspect it when:** zero-operation or idle memory-mapper submits under `nv_rs_rmapi_lock` spend extra CPU
  pumping unrelated active mappers while another process holds a fast semaphore-surface waiter.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`handle_mem_mapper_ctrl`, `poll_semsurf_waiters_and_queue`,
  comment `stock divergence SD-4347`).
- **Status:** open.

## Failed teardown

### SD-49: memory kept after an unconfirmed GSP-RM stop, freed only by a requested reset
- **Stock:** `kgspUnloadRm_IMPL` returns the failure of `kgspTeardown_HAL`, but `kgspDestruct_IMPL` frees the boot
  arguments, logs, RPC queues and boot image whatever it was (580.178.04 `kernel_gsp.c:4319-4430`). It keeps nothing
  and has no switch.
- **nvdriver:** a teardown that cannot prove the stop keeps the DMA contexts, GSP images and GSP queues, each with a
  reference to the device and to the module (`nv_rs_retain`). Root can write the PCI address of the GPU to
  `/sys/bus/pci/drivers/nvidia_rs/release_retained`. The GPU must have no driver and no virtual functions, and must
  support FLR. The driver turns bus mastering off, resets the function by FLR (never by a bus reset), and waits up to
  4 s for the GSP falcon to halt and the GPU's own boot to complete, the two checks stock makes after an FLR
  (`gpuWaitForGfwBootComplete_TU102`, 580.178.04 `kern_gpu_tu102.c:437`, 620.85.02 `:462-498`). It frees the kept
  memory only if the function then answers with bus mastering off and no transaction pending, and BAR0 shows no sign
  of GSP-RM: WPR2 is clear (`0x1fa828` bits 31:4, `kgspIsWpr2Up_TU102`) and the GSP RISC-V core is not active
  (`kflcnIsRiscvActive_HAL`). The config checks alone prove nothing, they held before the reset too. Both states are
  logged before and after. Display buffers parked for the GPU are freed when the module unloads.
- **What the check proves:** if WPR2 was set before the reset (`before the FLR: WPR2 hi`), a clear WPR2 proves the
  reset. If it was already clear, the check is only a consistency check: it could pass although the FLR did nothing.
  The core bit covers only RISC-V mode, and copy engines, host, SEC2 and PMU are not looked at. As a second sign the
  driver sets bit 0 of `NV_PBUS_SW_SCRATCH(30)` (`0x1478`) before the FLR and logs whether the FLR cleared it (`reset
  witness: cleared`, `survived`, `could not be set`). It decides nothing: nobody has verified that an FLR clears that
  register. The bit is stock's `GPU_RESET_REQUIRED` (`gpuSetResetScratchBit_GP100`). Stock never clears it (no caller
  of `gpuUnmarkDeviceForReset`) and reports the recovery action "GPU reset" while it is set
  (`_gpuRefreshRecoveryActionInLock`, 580.178.04 `gpu.c:7007`, 620.85.02 `gpu.c:7555`), so a mark that survives is
  taken back, unless it was set before. Stock keeps the bit for out-of-band monitoring too (`kern_gpu_gp100.c`,
  comment above `gpuSetResetScratchBit_GP100`), so a management controller can see it for the length of the reset. A
  mark that was already set before the switch was used (firmware timeouts, forced shutdown) is left alone: if the FLR
  does not clear it, it stays after a successful reset, and stock then keeps asking for a reset that has already
  happened.
- **Skipped before and after the FLR:** stock prepares a reset (620.85.02, 580.178.04 has the same steps). On Turing
  it shuts NVLink down and unlinks peer-to-peer (`kbifPrepareForFullChipReset_GM107`, `kernel_bif_gm107.c:1291`), then
  clears the engines in `NV_PMC_ENABLE`, among them graphics, copy, host, PMU, display and SEC2
  (`kernel_bif_tu102.c:670-697`, `:734-755`; also `kbifDoFullChipReset_GP10X`, `kernel_bif_gp10X.c:73-81`). For Ampere
  and Ada it says that an FLR needs no preparation besides NVLink unless peer-to-peer is in use
  (`kernel_bif_ga100.c:438-446`). After the FLR it clears the outstanding downstream read counter on Ampere and Ada
  (`kernel_bif_ga100.c:670`; a stub on Turing); no open code reads that counter. If the FLR fails it falls back to a
  secondary bus reset (`kernel_bif_tu102.c:759-763`). Of all this the switch only does what stock does on Turing right
  before the trigger: bus mastering off, wait for pending transactions (`kernel_bif_tu102.c:562-584`; Linux
  `pcie_flr()` waits too).
- **Why skipped:** the engine masks would be written under firmware that may still run and owns those engines, nobody
  has tried that, and after a failed FLR the engines would stay off. NVLink and peer-to-peer need driver state that is
  gone after the unbind. The bus reset also hits the companion functions, and AGENTS.md section 2 forbids it. One bare
  FLR on an RTX 2080 with WPR2 stuck was followed by a normal boot (2026-12-16).
- **Limits:** only Turing, Ampere and Ada have a known rule for "no sign of GSP-RM"; other GPUs are refused before the
  reset, and so are a GPU whose BAR0 reads all ones and a GPU in D3hot without `No_Soft_Reset`. The companion
  functions (audio, USB, USB-C) are not checked: unbind them first (docs/INSTALL.md). A teardown worker can give up
  more memory after a release; that needs another write and another FLR. The GPU stays refused until the module is
  reloaded. Memory kept while the module already unloads is lost until the next reboot. Not freed: client and UVM
  pages given up with `nv_rs_rmapi_os_abandon_pages` (they do not pin the module), a DMA context whose PCI lease could
  not be released because its transactions never drained (`PCIe DMA quiesce failed, keeping PCI lease`), and memory
  kept for a device that was since removed from the bus and found again.
- **Why:** firmware that still runs may write to freed memory. Without the switch the pinned module needs a reboot. A
  reset at unbind or unload would be automatic, but some machines must never have a GPU reset (AGENTS.md section 2).
- **Stock's likely reason:** guess: the falcons were reset just before, so a failed unload is taken as stopped.
- **Suspect it when:** `rmmod nvidia_rs` says the module is in use after `GSP-RM not confirmed stopped`, or a GPU was
  reset without another cause (dmesg: `after the FLR: WPR2 hi`, `FLR done, N retained sets freed`). Stock or
  `nvidia-smi` reports that the GPU needs a reset after a release (dmesg: `the reset mark may still be set`, or `reset
  witness: survived` with bit 0 set in the first value). After a release the next load fails in the GPU's own boot,
  FWSEC or Booter, an engine does not start, or an NVLink peer reports errors: the skipped preparation above.
- **Code:** `kernel-open/nvidia/dma_adapter.c` (`nv_rs_retain`, `nv_rs_free_retained`),
  `kernel-open/nvidia/pci_adapter.c` (`nv_rs_pci_flr_unbound`), `kernel-open/nvidia/pci_driver.c`
  (`release_retained_store`, comment `stock divergence SD-49`), `src/nvidia/src/gpu/ga10x_gsp.rs` (`gsp_after_reset`).
- **Status:** open.

### SD-91: context buffers whose unmap or TLB invalidation failed are kept until the VA space retires
- **Stock:** the unmap has no result that the free could use. `shrkgrctxDetach_IMPL` unmaps the buffers when the channel
  goes (580.178.04 `kernel_graphics_context.c`, `kgrctxUnmapAssociatedCtxBuffers_IMPL`), through
  `kgraphicsUnmapCtxBuffer_IMPL` (`kernel_graphics.c:2018`) and, for the main buffer, `_kchannelClearVAList`
  (`kernel_channel.c`). Both end in `dmaUnmapBuffer_GM107` (`virt_mem_allocator_gm107.c:2904`), which drops the status
  of `vaspaceFree`. Below it `gvaspaceUnmap_IMPL` only asserts on a failed `mmuWalkUnmap` (`gpu_vaspace.c:2252`), and
  the void `kgmmuInvalidateTlb_GM107` gives up silently when the invalidation times out (`kern_gmmu_gm107.c:103`).
  `kgrctxFreeAssociatedCtxBuffers_IMPL` frees the main, PM and patch buffers with `memdescFree` once the context has no
  objects left, whatever became of the unmap. `kflcnFreeContext_IMPL` does the same with a falcon context buffer
  (`kernel_falcon.c:332-335`).
- **nvdriver:** `tsg_release` frees a group's main, PM and patch buffer only when the unmap and the TLB invalidation
  succeeded. Otherwise it records them with the root of their VA space, in a slot reserved before they were mapped; if
  there is none, they stay on the dead TSG slot, which is not reused. `retire_vas` frees them after a confirmed
  invalidation of the root and before the root's tables are freed. Buffers of a root that never retires wait for
  `release_all`, when the GSP-RM session ends. If a failed `gr_object_alloc` cannot take its mappings back, the live
  group keeps the buffers, and the next GR object in it gets `EBUSY`.
  The falcon context buffer of a video channel is recorded the same way (`unmap_falcon`), at the channel's release or
  when a failed `media_object_alloc` takes it back.
- **Why:** after a failed unmap or invalidation the GPU may still reach the buffers through `root`, and their pages would
  go to the next allocation.
- **Stock's likely reason:** guess: the channel is off the runlist by then, so nothing uses the context's mappings, and a
  GPU whose TLB invalidation times out is expected to be reset.
- **Suspect it when:** after a failed unmap or TLB invalidation, the kernel-side video memory stays in use although the
  clients are gone (`kernel-side video memory full` in dmesg), or a new channel group or GR object is refused.
- **Code:** `src/nvidia/kernel/ga10x_objects.rs` (`UnretiredGrBacking`, `record_unretired_gr_backing`,
  `drain_unretired_gr_backing_for_root`, `unmap_falcon`, `Tsg::retain_gr_backing`, comments `stock divergence SD-91`).
- **Status:** open. Tested on the host only.

### SD-182: a program cannot free anything in a client that used a GPU whose GSP-RM ended without a confirmed stop
- **Stock:** the free goes on whatever GSP-RM says. `clientFreeResource_IMPL` only asserts the answer and then deletes
  its own object (580.178.04 `src/nvidia/src/libraries/resserv/src/rs_client.c:843-849`), and with it the pages.
- **nvdriver:** `NV_ESC_RM_FREE`, the two frees of `NV_ESC_RM_VID_HEAP_CONTROL` and `NV_ESC_RM_UNMAP_MEMORY_DMA` answer
  `NV_ERR_INVALID_STATE` and do nothing in a program's client that has used such a GPU, whichever GPU the object is on.
  Another client of the same program that has not used it goes on as before. The client's memory stays allocated, also
  after the program has ended, until the stop of the GPU is confirmed. Nothing confirms it later for a GPU that stays
  quarantined, so then it takes a reboot.
  Pages whose unmap on such a GPU was not confirmed before it ended stay allocated in the same way, whoever owned them.
  Each later free that is not refused tries their unmap again, whichever program it comes from.
  The display module gives out no new buffer for such a GPU and exports no system-memory buffer from it
  (`kms_alloc_memory`, `kms_export_dmabuf_sgt_fd`), so a compositor that keeps asking does not add to that memory.
  Two cases remain: a buffer given out while a boot or an end of the GPU is still in progress, and a buffer from before
  that has an RM handle (`kms_export_memory_fd`), which an import made afterwards also keeps.
  Not covered: the display module's own client, whose frees go on as before, so a buffer that the display writes to can
  be handed out again; and the program's memory on a second GPU, if the last close of that GPU's node comes before the
  close of its control node.
- **Why:** the GPU may still write to memory that the client had mapped on it, whoever gets the pages next.
- **Stock's likely reason:** guess: the falcons were reset just before, so a failed unload is taken as stopped (SD-49).
- **Suspect it when:** after a GPU was lost or `GSP-RM not confirmed stopped`, a program gets `NV_ERR_INVALID_STATE`
  (`0x40`) from every free in one of its clients, also for objects on its other GPUs, and that memory stays in use after
  it has ended.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`refuse_quarantined_free`, comment `stock divergence SD-182`),
  `src/nvidia/kernel/gsp_route.rs` (`ended_gpu_may_dma`), `kernel-open/nvidia-modeset/nvidia_rs_modeset.c`
  (`nv_rs_modeset_gpu_quarantined`).
- **Status:** open. Tested on the host only.

### SD-102: GA10x context buffers that do not fit the kernel-side area come from 32 MiB chunks of the client heap
- **Stock:** each GR context buffer is its own allocation from the whole FB heap. 580.178.04
  `kgrctxAllocMainCtxBuffer_IMPL` creates it with `ADDR_UNKNOWN` (`kernel_graphics_context.c:1159`) and allocates it
  through `memdescTagAllocList` (`:1177`); the patch and PM buffers do the same (`:1246`, `:1335`). It does not zero
  them there. A falcon context buffer is zeroed by the CPU (`memmgrMemDescMemSet` with `TRANSFER_FLAGS_NONE`,
  `kernel_falcon.c:159`; `memmgrGetMemTransferType`, `mem_utils.c:68`).
- **nvdriver:** before a GR, 2D, inline-to-memory or media object, `rmapi_node::spill_top_up` lends the fixed
  kernel-side area 32 MiB, 2 MiB-aligned chunks of the client heap (at most 8, owned by internal client `KERNEL_SPILL`;
  above the BAR1 window when there is a free chunk there, else anywhere in the heap)
  until two context sets would be placed. After such an object, a free or a file's close, whose clients are freed
  (`spill_after_free`), it gives an empty chunk back
  once the area alone would place four; every chunk goes back when the session ends with GSP-RM confirmed stopped
  (`on_ga10x_dma_quiesced`: suspend, a runtime park) or with the GPU.
  `Ga10xMem::alloc_ctx` puts GR and falcon context buffers in a lent chunk first, and in the area only while it keeps
  half of it free (`ctx_headroom`) for page tables, instance blocks and USERD; with no chunk lent, anywhere in the area.
  Half, not an eighth: each client brings its own page tables, instance blocks and USERD, and with an eighth 32
  concurrent Vulkan clients filled an 80 MiB area on an RTX 3060 (stock runs 96).
- **Why:** the area is sized for a fixed number of contexts (`plan_internal_vram_split`); on a 256 MiB BAR1 it filled and
  GR objects failed with `NV_ERR_NO_MEMORY` (#2489). Chunks keep the area's own bitmap allocator. `alloc_ctx_zeroed`
  zeroes every context buffer with the copy engine, since both can hold what an earlier context left. That waits behind
  queued scrubs, so then the CPU zeroes a buffer of the area through the 1:1 BAR1 window. A lent chunk, or an area above a
  small BAR1, still waits. So does a buffer whose window cannot be mapped.
- **Stock's likely reason:** stock has one heap (PMA) for RM and clients, so there is no area to outgrow.
- **Suspect it when:** a context made right after a large free takes up to one zero of the video memory longer (0.4 s
  on an RTX 4090) while chunks are lent or with the area above a small BAR1, free video memory reads up to 256 MiB lower
  than stock while context-heavy workloads run, a client allocation of nearly all free memory fails while context
  buffers are live, or dmesg shows `could not lend a client-heap chunk` or
  `kernel-side video memory full (in use, wanted, lent in use, chunks lent)` with 8 chunks lent, or
  `kernel-side video memory full (in use, wanted)` (a page table, instance block or USERD) while chunks are lent: the
  headroom was too small.
- **Code:** `src/nvidia/kernel/ga10x_mem.rs` (`SPILL_CHUNK`, `alloc_ctx`, `ctx_headroom`, `fits`, `spill_wanted`),
  `src/nvidia/kernel/rmapi_node.rs` (`spill_top_up`, `spill_lend`, `spill_after_free`),
  `src/nvidia/kernel/ga10x_objects.rs` (`alloc_ctx_zeroed`), comments `stock divergence SD-102`.
- **Status:** open.

### SD-116: ACR unload image and PMU mappings kept after an unconfirmed PMU stop on GV100
- **Stock:** logs a failed ACR unload and frees the memory anyway. `_nv016972rm` frees the unload image on every path
  (the failure branch `0xa3fad2` joins the normal one at `0xa3f831`), and the shutdown `_nv000842rm` frees the PMU
  buffers (`_nv051856rm`) whatever the unload pass returned (580.178.04 `nv-kernel.o_binary`).
- **nvdriver:** differs on purpose. It frees the unload image only if its address was never given to the PMU, or if the
  unload succeeded and the PMU was seen reset and halted. The PMU mappings and their buffers follow the same stop rule.
  What is kept stays with its DMA context, even with bus mastering confirmed off.
- **Why:** a PMU that did not stop may still use this memory, and the next open turns bus mastering on before it resets
  the PMU. No PMU hang was seen on hardware; a PMU read of the freed image is not ruled out, a write neither found nor
  excluded. A halted PMU whose unload status is an error (GV100: SEC2 `MAILBOX0`) is kept too, with no known hazard.
- **Why there is no recovery owner:** it would release only BAR0. GV100 has no verified reset rule (SD-49), so the memory
  and its DMA token would stay, and the GPU would still need a successful unload. It would also let a rebind turn bus
  mastering on while the old PMU may still run.
- **What it costs:** the bring-up or session teardown fails. The next open on the same binding is allowed; if a protected
  region is still set, it only tries the unload again. Unbinding frees nothing: BAR0 stays claimed, so a rebind gets
  `-EBUSY`, and `rmmod` fails because the context holds the PCI lease that pins the module. Only a reboot clears this.
  Each case uses one of 160 module-wide DMA tokens; with none left, no new PCI DMA context can be created.
- **Stock's likely reason:** guess: it expects the unload to succeed and has no path that keeps the memory.
- **Suspect it when:** dmesg has `a DMA context was dropped open` and bring-up note `41430074` (bit 0: the image), then a
  rebind fails with `-EBUSY` or the module cannot be unloaded.
- **Code:** `src/nvidia/kernel/acr_bringup.rs` (`unload_step`, `cleanup`). **Status:** open.

### SD-141: the GV100 fan goes back to the card when our runtime ends, and an image that does not come up keeps memory
- **Stock:** PMU PostUnload `_nv052515rm` (580.178.04 `nv-kernel.o_binary`, `0xa1ab70`) starts the ROM's PreOS image
  (app 1) on the PMU, on a Tesla V100 too, and that image runs the fan. It does so whenever a loaded GPU state is
  unloaded: at the last close, and for standby and hibernate (`_nv031035rm`, `0x5e4362`). Not after a failed first open,
  and not while the GPU enters GC6 (`GPU+69e4` is 1, set only at `0x5e6ece`). It only logs a failed start
  (`0xa1acb9`), and waits for the image (`MAILBOX0` bit 8, 200 ms) only if `PMU+ee1` is set.
- **nvdriver:** the same start sequence and the same other skips, with these differences:
  - It runs when our runtime ends: at unbind or `rmmod`, because the runtime outlives the last close. Until then the PMU
    firmware we loaded has the fan. The image is read from the PROM at that point, in stock at the first open.
  - It does not run for a system suspend, a hibernate or a runtime suspend (`suspending()`): the PMU stays halted until
    the resume, as before. Nor when a resume fails after the ACR load, nor without a flush page. Not tried on a card.
  - It runs after a PMU stop SD-116 accepts, even with PMU mappings kept, also when a first open failed after ACR load.
  - It always waits up to 200 ms for `0x1598` bits 15:12 = 1 and `MAILBOX0` bit 8. If they do not come, or the start
    fails after the PMU got the addresses, both image buffers, the flush page (in `0x100c10`) and bus mastering stay.
- **Why:** the image must not lose memory it may still read. By our disassembly of two ROMs (one reader) it makes no
  external transfer after it sets the `0x1598` field, and sets bit 8, which the start cleared, later still.
- **Unknown:** what `0x137650` bit 24, which stock sets first, does; and whether stock has `PMU+ee1` set on these boards.
- **What it costs:** in the kept case the same as SD-116: `-EBUSY` at the rebind, and no `rmmod` until a reboot.
- **Stock's likely reason:** guess: a card without a driver must cool itself, and a failed open is not seen as an end.
- **Suspect it when:** the fan stands still in a suspend or after an unbind (no `41430060`, or not 0), `41430074` has bit 3, or the duty stays as it is after the last close, where stock's moves to the ROM's curve.
- **Note:** section 12.2 (b) of `analysis/closed-driver-580/acr-load-implementation-notes.md` does not apply to GV100.
- **Code:** `acr_bringup.rs` (`hand_back_fan`, `cleanup`). **Status:** open. To do: follow stock at a suspend; untried with the image running, and memory kept after a failed start should not go into one.

### SD-2888: Maxwell sysmem flush page is kept on unbind if `0x100c10` cannot be cleared

- **Stock:** MIT `open-gpu-kernel-modules` 580.178.04 `kmemsysDestruct_IMPL` (`src/nvidia/src/kernel/gpu/mem_sys/kern_mem_sys.c:396-399`) unconditionally sets `sysmemFlushBuffer = 0` and frees/destroys `pSysmemFlushBufferMemDesc` on teardown without clearing `NV_PFB_NISO_FLUSH_SYSMEM_ADDR` (`0x100c10`) or retaining the page or BAR0 claim if the register still names it.
- **nvdriver:** In `LiveEnginePool::finish_retire_removed_pci_slot`, if `maxwell_flush` was still programmed (its `0x100c10` clear in `defer_pci_removal` could not be confirmed) and the GPU is still present (`!nv_rs_pci_is_disconnected`), the DMA context is handed to the PCI claim via `abandon_pci()` instead of freed. That keeps the flush page mapped and keeps BAR0 claimed (so no driver can bind the GPU until it is unplugged or the host reboots, as `release_retained` resets no GPU before Turing). Only if `0x100c10` read back 0 or the GPU is disconnected is the page freed via `force_close()` (falling back to `abandon_pci()` if `force_close()` fails).
- **Why:** If the GPU remains in its slot with `0x100c10` still holding the old DMA address, a subsequent driver that enables bus mastering before reprogramming `0x100c10` could issue a `SYS_MEMBAR` read to freed memory (and fault behind a translating IOMMU).
- **Stock's likely reason:** Guess: stock expects the next bind of its own driver to reprogram `NV_PFB_NISO_FLUSH_SYSMEM_ADDR` before enabling engines and has no retained-DMA / BAR0-claim quarantine path.
- **Suspect it when:** After an unbind where clearing `0x100c10` failed on a still-present Maxwell GPU, dmesg logs `quarantined DMA context retaining 1 allocations; backing held until removal and drain`, a subsequent bind fails with `-EBUSY`, and `nvidia_rs_dma_retention` stays held until the GPU is unplugged or the host reboots.
- **Code:** `src/nvidia/kernel/rmapi_engine.rs` (`LiveEnginePool::finish_retire_removed_pci_slot`, comment `stock divergence SD-2888`).
- **Status:** open.

## VBIOS Fan 2.x admission

### SD-85 — Fan Cooler Table extent is checked before classification

- **Stock**: 580.178.04 `_nv000199rm` dispatches to `_nv013029rm`, which reads entries individually, skips non-cooler types and attempts insertion at each active entry's slot (loop at `0x2b4402`, insertion at `0x2b43f0`).
- **nvdriver**: Rejects an extent outside the PROM window before inspecting entries across the fan cooler, policy, and fan-test tables. A fully bounded table is confirmed passive at any count when every entry type was read successfully and none is active. A failed PROM read or a table above 32 rows with an active type returns unknown (and leaves fan tests unpublished).
- **Why**: An active prefix cannot establish a valid cooler, policy, or fan-test group from an oversized or truncated declaration. Confirmed passivity suppresses the legacy PWM fallback.
- **Stock's likely reason**: The stock loop constructs objects as it reads them and can report failures during the walk.
- **Suspect it when**: A truncated table or an oversized table with an active entry falls back to unclassified fan capability or rejects an otherwise active fan-test table.
- **Code**: `src/nvidia/src/rmapi/nvml_ctrl.rs` (`PerfGroupTable::fan_coolers_built`, `fan_cooler_mask`, `fan_policies_built`, `try_read_prom_vbios_fan_tests_into`).
- **Status**: Open.

### SD-145: a GV100 fan that nvdriver does not drive is not reported

- **Stock:** 580.178.04 answers `0x2080852e` with the cooler mask and `0x2080852f` with the speed that it asks the PMU
  for (`_nv057639rm` `0x463880`). On two Quadro GV100 NVML shows one fan at 27 to 45 %, 1,010 to 1,699 rpm.
- **nvdriver:** reports the cooler and its PMU status if this driver turned on fan control (SD-187). With
  `v100_fan_control=0` or unusable fan tables (SD-144), `0x2080852e` returns OK and writes nothing for a 580 client.
  `0x2080852f` and `0x20808530` return NOT_SUPPORTED. NVML and `nvidia-smi` show no fan. The register pair
  `0x200d8`/`0x200dc`, which gives the fan speed of other chips here, is not read on GV100.
  `0x2080c531` sets a cooler's speed, bounds and overrides, in stock for administrators only (`_nv027028rm` `0x464eb3`,
  `_nv027029rm` `0x465e03`, `_nv013271rm` `0x466860`). It is not implemented here: an administrator gets NOT_SUPPORTED
  (0x56), and the access check refuses everybody else before that with INSUFFICIENT_PERMISSIONS (0x1b). So NVML can show
  the settings of a published cooler, but its calls that set a speed fail.
- **Why:** the pair is not the GV100 fan's. On both boards it stayed at `0x010000d8`/0, "active, 0 %", while stock
  turned the fan; a passive Tesla V100 holds the same words. No answer is better than a wrong speed, and without fan
  control the PMU has no cooler to ask for.
- **Stock's likely reason:** not applicable: it has the PMU's answer.
- **Suspect it when:** `nvidia-smi` shows `N/A` as the fan speed of a Quadro GV100, or NVML gives its settings but
  refuses to set a speed.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`update_live_telemetry`) and
  `src/nvidia/src/rmapi/nvml_ctrl.rs` (`fan_cooler_get_control`), comment `stock divergence SD-145`.
- **Status:** open for fans nvdriver does not drive and for setting a speed.

### SD-232: the fan info reply of a Maxwell or Pascal clears the client's buffer

- **Stock:** 580.178.04 never clears the buffer of `0x2080852e`. It writes the fields of the coolers in the ROM, or
  nothing (`_nv057638rm` `0x463800`), on every chip.
- **nvdriver:** on a Maxwell or Pascal it knows a fan by its PWM output only. It clears the 528 bytes, then sets the two
  cooler masks and cooler type 3. Stock's reply can only hold type 1 or 2 (`_nv027003rm` `0x4629da`, `0x4629df`). Byte
  0, the index bytes and the cooler's fields, which stock writes for a cooler, stay zero.
- **Why:** what stock's fan object holds on these chips is not established, and zeros are better than guessed fields.
- **Stock's likely reason:** not applicable: it has read the board's cooler table.
- **Suspect it when:** a client that does not send zeros gets other bytes than from stock outside the known fields, or
  any client reads cooler type 3 or zero fields for a Maxwell or Pascal fan.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`fan_cooler_get_info_with_pmu`). **Status:** open.

### SD-94 — Fan Policy ROM inspection preflights the last token and entire table

- **Stock**: 580.178.04 `_nv037435rm` updates the Fan Policy pointer after successful token unpack. `_nv013030rm` walks v1 rows individually, skipping types other than 1.
- **nvdriver**: The host view requires an admissible final BIT P v2 entry and the full declared table extent before inspecting a policy. Candidates are limited to E32 slots and references. The normal stock construction and controller checks are outside this view.
- **Why**: A malformed final token or truncated declaration cannot supply an authoritative policy candidate. Keeping raw references bounded lets callers check them independently.
- **Stock's likely reason**: Guess: stock needs no check up front because it handles each item as it reads it. `_nv037435rm` goes on to the next token when one fails to unpack. `_nv013030rm` builds an object for each type-1 row and returns an error at the first row it cannot read.
- **Suspect it when**: The checked host view refuses a malformed token or table whose earlier bytes contain a type-1 policy.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`Vbios::gv100_fan_policy_candidates`).
- **Status**: Open.

### SD-119: some GV100 fan cooler rows are refused where stock would encode them

- **Stock**: 580.178.04 `_nv027035rm` keeps the whole word of `0x204b0` as the `MAXFAN` event mask (`0x4657c0`, `_nv059084rm` `0xa8a610`) when `OBJPMU+0x928` is set, as on GV100 (`_nv052503rm` `0xa11be8`), and `_nv051586rm` (`0x96daa0`) tests only bit 27 of `0x118f10`. A fault word passes both. Stock also encodes type-1 rows, other row lengths and other PWM sources, does not limit the PWM period (`_nv051645rm`), admits equal RPM or duty bounds when `OBJPMU+0x91a` is clear (`_nv027030rm`, `_nv027031rm`), and handles a nonzero floor duty behind `OBJPMU+0x926` and a board table (`_nv013272rm`, `_nv013273rm`). A cooler table header over 5 bytes lists cooler roles, and bit 0 of its ninth byte becomes byte `+0x0c` of the group (`_nv013029rm`, `_nv013262rm`). Each cooler object reads the registers for itself. A policy group whose table header names a slot without a policy fails (`_nv027128rm` `0x469167`, `0x4691a2`), and so does a table with more than one policy while `OBJPMU+0x92b` is clear, as on GV100 (`_nv013030rm` `0x2b4a13`). A failed or empty cooler group ends the fan setup before the policies (`_nv027163rm` `0x46de1b`). A SET clears its region and then fills it (`_nv017944rm` `0x942430`).
- **nvdriver**: The encoder of a class 0x16 row refuses all of these, and the group refuses a table header over 4 bytes. One refused row refuses the group before anything is written. The registers are read once for all rows. The named slots and the number of policies are not checked, and the policy group does not ask for a staged cooler group: the caller must. The region is not cleared first: every byte is written once, rows before the header.
- **Why**: A fault word is not a mask, and `0xbad.....` has bit 27 set, so it would pass as an enabled fan source. The other forms are in none of the eight VBIOS images seen, so there is no stock row to compare with.
- **Stock's likely reason**: Guess: stock trusts register reads after devinit, and one parser serves all boards.
- **Suspect it when**: A GV100 board with a fan gets no class 0x16 row although stock drives its fan.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`Vbios::write_gv100_fan_cooler_set_row`), `src/nvidia/src/gpu/fan_cooler.rs` (`read_max_fan_event_mask`).
- **Status**: Open. In the module only the fan session code of `pmu_bringup.rs` uses the group writer. A board refused for unknown ROM tables starts without fan control; one whose ROM tables confirm a usable active fan fails the open when its fan registers fail to read or are rejected (SD-185).

### SD-144: a GV100 fan table with a row we cannot use is unknown, not passive

- **Stock**: 580.178.04 `_nv013029rm` builds cooler types 1 and 2 (`0x2b4253`, `0x2b4258`) and `_nv013030rm` builds policy type 1 (`0x2b4788`). Both skip every other type without an error. If no cooler or no policy is left, OBJFAN_INIT returns 0x56 (`_nv027043rm` `0x462eb8`, `_nv027079rm` `0x467b00`) and the open goes on without the PMU fan loop. Stock then looks for a `FAN_PWM` pin in the DCB (`_nv027162rm` `0x461bb5`) and can switch it on (`0x461dbd`). A GPIO row with the skip flag is not a pin for stock (`_nv059910rm` `0x2b6e40`), and stock takes the pin away again when `GPU+0x970` is set (`_nv027162rm` `0x461a60`, `0x461d5e`). Stock reads the pins from DCB 4.3 too (`_nv000066rm` `0x24d78c`) and from a GPIO table of version 4.0 (`_nv059910rm` `0x2b6b28`), and goes on without a pin when there is no DCB or no GPIO table. It also reads a policy table of version 2.x (`_nv000200rm` `0x2b5126`) and treats a cooler table header of 5 bytes like one of 4 (`_nv013029rm` `0x2b4196`, `0x2b4470`).
- **nvdriver**: Only type 0 is an empty row. Any other row that our SET encoders refuse (SD-94, SD-119) makes the cooling class unknown, as does a cooler without a policy or a policy without a cooler. So do a policy table of version 2.x, a cooler table header of 5 bytes, more than 32 cooler rows beside a policy, and two empty tables on a board whose GPIO table has a `FAN_PWM` row, with or without the skip flag, or whose pins we cannot read: no DCB, a DCB that is not 4.0 to 4.2, no GPIO table, or a GPIO table that is not version 4.1 with complete rows.
- **Why**: "Passive" means that nothing on the board needs a fan command. A row we do not understand cannot show that, and neither can a fan pin that we would leave alone.
- **Stock's likely reason**: Guess: skipping unknown types lets one parser read tables with newer row types.
- **Suspect it when**: A GV100 board is reported with an unknown cooling class although stock runs it without the PMU fan loop.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`Vbios::gv100_fan_table_summary`, `RomRows::fan_slots`).
- **Status**: Open. SD-185 says what an open does with an unknown board.

### SD-185: what a GV100 open does when its fan cannot be turned on

- **Stock:** 580.178.04 `_nv027073rm` sends the cooler SET (`0x45d999`), the policy SET (`0x45d9f6`) and FAN_LOAD(1)
  (`0x45da3c`) and stops at the first error. The engine loop accepts 0 and 0x56 (`0x5dc4d8`); any other status fails the
  first open. The THERM client comes first: the fan client needs its bit 0x23 (`_nv016254rm` `0xa68a94`), which follows
  THERM's own SETs (`0xa68b7f`, `0xa68bbe`). After a failed THERM SET the bit stays clear, so no fan command is sent.
  One caller drops that status (`_nv059144rm` `0xa68dfe`); whether something else then ends the open is not established.
  A third fan group (`0x45dac7`) is never filled on a GV100: that needs `PMU+0x91b` (`0x46de38`).
  FAN_LOAD needs `PMU+0x919`, else the status is 0x40 (`0x45da27`).
- **nvdriver:** `runtime_pmu_fan_start` sends THERM classes 0x22 and 0x23 (unless the voltage load did), then stock's
  three commands, with stock's rule for the status. The differences:
  - A reply that is not clean fails the open whatever its status (SD-28). So does a 0x56 for a command never sent.
    After a failed first open our teardown runs: fan close (SD-135), confirmed PMU stop, hand-back (SD-141).
  - A failed THERM group fails the open too: without it the fan cannot be controlled.
  - THERM's other commands are not sent. Two cards followed their ROM curve without them in a reference run.
  - An unknown board (SD-144) goes on without fan control. So does any board with `v100_fan_control=0`. If the ROM
    tables confirm a usable active fan, a clear `0x118f10` bit 27 fails the open (`-5`, logged status `0x40`). So does
    a zero `0x204b0` mask if the fan has a hold time; without one the driver does not read that register. (Stock
    returns `0x40` when PWM source resolution fails at `_nv027035rm` `0x46587f`, or when the `MAXFAN` mask is zero with
    a non-zero hold time at `_nv027031rm` `0x46554c`, failing the open at `0x5dc4d8`.) A failed read or bus-error word
    (`0xbad0_0000..=0xbadf_ffff`, `0xffff_ffff`) on a register that it does read also fails the open (`-5`, logged
    status `0x40`); this is stricter than stock, which tests only bit 27 (`_nv051586rm` `0x96dbbe`) and a non-zero
    mask (`_nv027031rm` `0x465393`) (SD-119).
  - Without a ROM image the open fails if bit 27 of `0x118f10` is set, or cannot be read. If it is clear, the open
    goes on. The image is missing if the PROM read failed, or if the PMU still ran at that point: the ROM's image was
    asked to stop and did not halt within 10 ms (bring-up note `4143002c`).
    An unreadable CPUCTL, including a fault word, also skips PROM capture and emits no stage 1 capture-failure note.
    Selecting the PMU power monitor does not bypass the stopped-PMU check before a PROM read.
  - Each of these cases logs one line. A board that its ROM calls passive logs nothing.
  - It comes after our voltage step, which may fail without failing the open. If that step stops the PMU, the fan
    commands fail too, and the open of a board with a fan now fails. Before, it went on at 1290 MHz.
  - If the driver has recorded a PMU halt at any later step of the start (after a fan reply, during the power groups or
    initial power read, or right before the worker parks), an open on a board with an active PMU-controlled fan fails
    before clocks rise or before the opener is let go, and runs teardown. Passive boards, unknown tables, and
    `v100_fan_control=0` keep their fallback.
- **Why:** a card under load whose fan stands at one speed can overheat. Devinit sets bit 27 on cards with a fan: read as
  1 on two Quadro GV100 and as 0 on a passive Tesla V100.
- **Without control for a moment:** from the stop of the ROM's image, in the ACR load, to FAN_LOAD(1), the fan keeps its
  last duty. On one card that was about 1 s, 25 ms of it after the PMU answered. Stock stops the image at the same place
  and sends THERM's SETs before its fan SETs; how long that takes is not measured.
- **Each start is a new one:** the first open after a bind, a resume and a runtime resume all run the whole start, with a
  new session and a new FAN_LOAD(1). If the fan start fails at a resume, the resume fails and there is no hand-back
  (SD-141): the fan keeps its speed until a later resume works.
- **At the end:** the voltage restore comes before the fan close. Stock's order there is not established.
- **Stock's likely reason:** guess: one rule for the whole engine loop.
- **Suspect it when:** a first open or a resume fails with -5 and the log has `GV100 fan ... so the open fails`.
  `v100_fan_control=0` lets it go on without fan control. Status 0xc0: the PMU had stopped or its queue had failed
  before the named step, which was not sent. The voltage line above it has the cause.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`pmu_fan_startup_pmu_alive`, `runtime_pmu_fan_start`,
  `pmu_fan_start_commands`) and `src/nvidia/kernel/bar1_bringup.rs` (`run_runtime_hold`), comment `stock
  divergence SD-185`. **Status:** open.

### SD-187: the PMU is asked for the state of a GV100's fan once a second

- **Stock:** 580.178.04 sends the cooler status query (unit 0x12, class 0x16, copy-out) from `_nv017936rm` (`0x941ef0`)
  when the control `0x2080852f` (`_nv057639rm` `0x463880`) or `0x20800522` (`_nv057636rm` `0x461ef0`) is called.
  Clients call them, and its SMBPBI code calls both too (`0x9a389f`, `0x9a2d66`). Its shared-data poller can call
  `0x2080852f` on a timer as well (`_nv055369rm` `0x60c731`, mask bit 0x40 `0x60b718`, period 100 to 1000 ms), but
  not on a GV100 by default: a client that asks for polled data gets 0x56 there (`_nv031543rm` `0x5e55a9`). Two
  properties would let it through: GPU `+0x981`, clear for chip index 0x23 (`_nv005825rm` `0xbfcb8b`), and `+0xe01`,
  which depends on the kind of RM and not on the chip (`0xbfc7be`). The registry key `RMDebugRusdPolling` = 2 lets it
  through as well (`0x5e559b`); the poller then runs once a client asks, for what it asks. Only for the RM with `+0xe01`
  does the key start it at init (`0x5e5922`, `0x5e5987`). No other sender was found in the RM's own init.
- **nvdriver:** `runtime_pmu_fan_status` sends the same query once a second from the runtime worker while the PMU's fan
  control is confirmed, and keeps the last answer. A failed query replaces it. It is the last thing that a tick does,
  after the clock is set and the readings are published: a query without an answer holds the worker once, for the
  default RM timeout or until 4 s after the start of the tick, whichever ends first. A GR reset or an HSHUB update waits
  only 5 s for the worker. With 2 s or less left until then, the tick skips the query and keeps the last answer. After
  2 s without a new answer the last one is dropped, in hwmon and in the RM node. While a timed-out PMU request (except the SD-219 pair)
  has no answer, also one for the voltage or the power, queries are refused with 0x63: they would fill the queue in
  about 14 s, and then each one would hold the worker. No query goes to a halted PMU, after the fan close, or to a board
  without a fan session.
  Stopping or retiring the PCIe GV100 worker immediately drops its cached hwmon duty and RPM.
- **For the control `0x2080852f`:** a client gets the last answer. After a failed query it gets that query's status, as
  stock gives its own. Codes that only this driver has become 0x65 (still no answer to an earlier request) or 0x40.
  After an answer was dropped for its age it gets 0x65 too; `nvidia-smi` shows `ERR!` (`Unknown Error` in `-q`) for
  0x65 or 0x40, whereas `v100_fan_control=0` or a passive board shows `N/A` (SD-145). At first open, the cooler is
  visible and its speed is pending (0x65) until the worker's first query, which runs on a tick outside the RM mutex.
- **Stricter than stock:** a reply that is not complete and clean gives no speed (SD-28); stock takes the row if the
  status is 0. A row whose type is not the one that was set gives none either; stock copies the type byte unchecked
  (`0x464a0a`). A reply with a bad checksum or unexpected message number gives back the queue slot but keeps the fan
  output area unavailable until the next PMU session. The fan reading stays unavailable until then while power control
  continues. Of several coolers only the first is read.
- **Why:** only the runtime worker uses the PMU queue, not the control path. An answer is about a second old, or older
  while ticks skip the query, and the query cannot interrupt a voltage or power step.
- **Stock's likely reason:** its control calls take the GPU lock and send PMU commands themselves.
- **Suspect it when:** a trace of the PMU queue has a class 0x16 copy-out command every second, or a fan speed is a
  second old, or older if the PMU takes more than 2 s for the other answers of a tick. Stage 13 of the power log has the
  status of the first query and of each change. Or a board with input limits stays at 555 MHz under load: no power is
  read while a fan query has no answer (SD-186).
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`runtime_pmu_fan_status`, `pmu_fan_cooler_status`), comment `stock
  divergence SD-187`. **Status:** open.

## VBIOS thermal channel admission

### SD-168: the clock samples of Maxwell, Pascal and GV100 are clocks that were read

- **Stock:** 580.178.04 adds a record to a ring of 100 for each clock change that it programs (`_nv021137rm`, called
  from `_nv050280rm`). `0x20809040` (`_nv057543rm`) returns the ring. A record has the PTIMER time, and flags and a
  source for each clock. A started card has at least the record of its first change. A Tesla P100 (observed on
  2026-12-25) has the graphics clock as domain `0x1000` with flags `0x01000008` and source 0, and the memory clock as
  domain `0x10` with flags 5 and source `0xb`. Some neighbouring records there have the same clocks.
- **nvdriver:** the live telemetry (`update_live_telemetry`) adds a record when the clocks that it reads differ from the
  last record. It runs at the end of the start and then about five times per second (every 200 ms). A shorter change can
  be missed, and the time is the time of the reading. The flags and the source are 0. There is no record if one of the
  two clocks cannot be read, so GP104 and GP108, whose memory clock nvdriver cannot read, have an empty log. The log
  starts empty at each activation. The graphics clock has the domain of `0x20809064`: on GM107 the
  doubled one, as in stock's captures (Tesla M10, Quadro K1200), or the plain one when its clock tables were not read (SD-157).
  On GV100 the log uses the sampled GPC clock and the HBM session's memory clock. GV11B still returns `INVALID_STATE`.
- **Why:** nvdriver does not program the clocks of Maxwell and Pascal, so there is no change to log. The samples are what
  the driver reads: on Maxwell the graphics clock of the PLL, on Pascal the graphics clock that is requested (`0x132a58`).
  The clock that a Pascal card runs at can be lower than the request.
- **Stock's likely reason:** guess: the log is for changes that the driver decides.
- **Suspect it when:** `nvidia-smi -q -d CLOCK` shows one clock sample and a duration of 0.00 sec, or "Not Found".
- **Code:** `src/nvidia/src/rmapi/clock_log.rs` (`ClockLog`, comment `stock divergence SD-168`),
  `src/nvidia/kernel/rmapi_node.rs` (`update_live_telemetry`).
- **Status:** open.

### SD-282: GV100 and legacy Maxwell/Pascal board-power samples come from the runtime worker

- **Stock:** 580.178.04 returns `0x2080a60b` from a 120-record PMU ring (`_nv058571rm` at `0x94e630`, `_nv052318rm`, `_nv052317rm`). Each record has a PTIMER timestamp, a validity word and power in milliwatts. The Falcon power policy code writes it after an evaluation.
- **nvdriver:** records the valid board-power measurements of the GV100 and legacy Maxwell/Pascal runtime tick using its existing PTIMER reading. GV100 returns an empty ring before a usable reading; non-GV100 physical boards return `NOT_SUPPORTED` (`0x56`) until a valid board-power sample is recorded (matching `_nv058571rm` when no power monitor is initialized, though before the first tick completes an initialized legacy board returns `NOT_SUPPORTED` rather than stock's empty `OK` reply). The driver adds no reading if board power or PTIMER could not be read.
- **Why:** we do not send PMGR LOAD (SD-213), so stock's PMU ring is not populated. The available data is the board-power reading used in our telemetry.
- **Stock's likely reason:** guess: recording each firmware evaluation keeps the times and the power-policy samples together.
- **Suspect it when:** the sample rate differs from stock or a card with no valid measurement returns an empty history.
- **Code:** `src/nvidia/src/rmapi/power_log.rs`, `src/nvidia/src/rmapi/gpu.rs` (`CMD_PMGR_A60B`, comment `stock divergence SD-282`).
- **Status:** open.

### SD-254: Maxwell, Pascal and GV100 report utilisation readings from the runtime worker

- **Stock:** `0x20802096` returns a ring of 72 samples. A sample has a time in ns and, for each of FB, GR, NVENC, NVDEC,
  NVJPG and NVOFA, the share of time that the engine was busy, the scale of a vGPU and the process on it
  (`ctrl2080perf.h`, `ctrl2080gpumon.h`, public source). Observed on two Tesla P100 (580.178.04, 2026-12-25), one busy
  and one idle: one sample every 167 ms, shares in 1/100 %, `count` 0, the tracker as the byte offset of the oldest
  sample, scale 1 in every block. A busy engine has a process and process 0 in the vGPU, an idle one has -1 for both. A ring that is not full
  was not observed there. On started GV100s the same control returned samples through NVML on stock 580.178.04.
- **nvdriver:** the live telemetry (`update_live_telemetry`) adds a sample about every 200 ms, with the PTIMER time and the
  shares that `0x2080a097` answers. The unit is 1/100 % as on stock, but the readings are whole percents: 42 % is 4200.
  Without a PMU sample the GR share is a running mean of "busy" and "not busy" at each tick, and the FB share is 0. A sample less than 1/71 of 10 seconds after the last one is left out. No
  process is named, also for a busy engine (-1 for both). GV100 uses the latest NVENC and NVDEC readings from its
  existing one-second PMU counter sample. An unavailable engine reading is 0. The request's `bufSize` is not
  checked. The ring starts empty at each activation; until it is full, the tracker is at a zeroed sample, as
  `ctrl2080perf.h` describes, and `count` is 0 then too. GV11B and GPUs with GSP-RM keep their answer.
- **Why:** the readings exist, and the tools that ask for samples get the numbers of the plain query.
- **Stock's likely reason:** guess: a sample per process needs the PMU's own sampling.
- **Suspect it when:** the samples of one GPU show no process, no video engine, or a memory share of 0 under load.
- **Code:** `src/nvidia/src/rmapi/util_log.rs` (`UtilLog`, comment `stock divergence SD-254`),
  `src/nvidia/kernel/rmapi_node.rs` (`update_live_telemetry`).
- **Status:** open.

### SD-140: GP102 to GP108 and GM107 answer the video clock as NVDCLK, from the SYS clock
- **Stock:** `0x20809064` gives SYS2CLK at 50 % for the public video clock (recorded on GP102, GP104 and GP106; GM107
  too), and `0x20809004` gives the actual SYS2CLK.
- **nvdriver:** on GP102 to GP108 except a Tesla P40 or P4 whose clock tables were read, `0x20809064` still names
  NVDCLK at 100 %, and `0x20809004` answers NVDCLK with the SYS clock. The shown value is the same half of SYS2CLK. It
  comes from the frequency request in `0x136e58`, which can be one step (12.7 MHz) above the actual clock in P0. Until
  the first read of that register a query for SYSCLK or NVDCLK alone (on a Tesla P4 also SYS2CLK) gets
  `NOT_SUPPORTED`, and a list gets 0 for them.
  A GM107 whose clock tables were read names SYS2CLK at 50 % as stock does. One without them (SD-157) names NVDCLK, and
  answers it from the live SYS2CLK when bit 27 of `0x137198` is set (stock reads it when its ClockManager loads). Before
  the first read a GM107 gives the default SYS clock (1200 MHz), not `NOT_SUPPORTED`.
- **Why:** NVML joins several clock tables by domain: a video domain that `0x20809019` does not list loses Max Clocks
  Video. nvdriver has them in stock's doubled domains only for GM107, GP100 and the Tesla P40 and P4. The status before
  the first read is our choice: it shows N/A in place of the clock of another chip.
- **Stock's likely reason:** guess: SYS2CLK drives the video engines on these chips.
- **Suspect it when:** a program asks `0x20809004` for NVDCLK itself, or the video clock in P0 is 12 or 13 MHz higher
  than under stock.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`video_clock_is_sys`, `CMD_CLK_GET_INFO_V2`),
  `src/nvidia/src/gpu/maxwell_clock.rs` (`gm107_video_is_sys2clk`).
- **Status:** open.

### SD-106 — Thermal ROM selection requires disjoint, complete table rows

- **Stock**: 580.178.04 `_nv013051rm` normalizes short device strides to three bytes during the iteration. The extended channel and adjustment readers (`_nv000263rm`, `_nv000261rm`) advance by the declared stride and read their fixed formats individually.
- **nvdriver**: Checks the complete declared extent against the owned ROM and rejects strides smaller than the fixed row formats.
- **Why**: The slot selector must establish each row's byte span before using it as a source of GPU bounds and calibration.
- **Stock's likely reason**: The existing firmware reader checks individual format reads as objects are constructed.
- **Suspect it when**: A truncated or overlapping thermal table makes checked device-0 slot selection unavailable.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`Vbios::p_v1_rows`, comment `Stock divergences SD-106 and SD-94`).
- **Status**: Open.

### SD-105 — GV100 class 0x23 SET image uses host admission and ROM device kinds

- **Stock**: 580.178.04 `nv-kernel.o_binary` `_nv000263rm` tests whether `_nv013051rm` left an object for the row's device at THERM `+0x7188` (`0x2a4978..0x2a49cb`). Without one, a class-1 row becomes a hole if THERM `+0x351` is set (`0x2a498f`, `0x2a4996`), otherwise the group fails. `_nv013051rm` sets that flag when it drops a device of kind 0x41 or 0x43..0x46 (`0x2a2bf4`). It returns 0x40 on a device row of kind 0x20, 0x21, 0x40, 0x42 or 0x60 (`0x2a2af4`). What stock does after that status was not traced beyond `_nv000264rm` passing it up.
- **nvdriver**: Three differences. (1) Admission: the caller's `admit` callback, a host-side gate with no stock counterpart, must accept every row on a device other than device 0. Device-0 rows are emitted without it. (2) Refusals where stock can send an image: a class-1 row on a drop kind is refused with the flag set or clear, while stock leaves a hole if it dropped that device and goes on to parse the row if it kept it (`0x2a49cd`). Class-1 rows on device 0 of kind 2, 3, 0x70 or 0x71, on kind 1 at a non-zero ordinal, and on kinds 4, 5, 0x72 and 0x73 are refused too. (3) An image where stock's device parser fails: only devices that a class-1 row references are checked, so an unreferenced device of one of the five kinds that return 0x40 does not stop the image.
- **Why**: The ROM gives device kinds, not the platform state that decides which devices stock keeps, and the encoder supports only five device classes.
- **Stock's likely reason**: Guess: stock constructs the device objects first, so a null test is enough and needs no separate gate.
- **Suspect it when**: The encoder refuses a ROM for which stock sends a class 0x23 SET, or returns an image for a ROM whose device table stock rejects with 0x40.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`rom_device_missing`, `write_therm_channel_group_image`, `require_thermal_gpu_device0`).
- **Status**: Open. Host-only encoder. Its image matches the stock captures of boots 04, 06 and 0c.

### SD-4857: Pascal `0x20808543` reports fixed `108_000` kHz `utilsClkFreqKhz` when thermal monitors are present

- **Stock:** 580.178.04 `_nv059442rm` (`0xa67029`–`0xa67085`) leaves `utilsClkFreqKhz` (`OBJTHERM+0x7730`) zero when the VBIOS Thermal Monitor Table 1.0 yields an empty E32 group, and otherwise queries `clkWhich_UtilsClk` (`0x12`) via `_nv021004rm` -> Clocks 2.0 `_nv020152rm` (`NV_PTRIM_SYS_UTILSCLK_OUT_SWITCH` `0x13718c` / `NV_PTRIM_SYS_UTILSCLK_OUT_LDIV` `0x13727c` mux and parent PLL/XTAL state, where `XTAL4X` resolves to `108_000` kHz via `_nv020519rm` `0x17`).
- **nvdriver:** `therm_monitors_info_tesla` returns `utilsClkFreqKhz = 0` when `therm_monitor_mask == 0` (matching Tesla P4, whose VBIOS table contains four `0xff` invalid rows) and `PASCAL_UTILSCLK_KHZ = 108_000` kHz when `therm_monitor_mask != 0`, without reading BAR0 `0x13718c`/`0x13727c` or SPPLL registers.
- **Why:** RM control paths do not yet wire the Clocks 2.0 `UTILSCLK` OSM3 mux/LDIV/PLL BAR0 graph (`0x20809004` at `gpu.rs:18054` and `gv100_pmu_tables.rs:3538` also use fixed `108_000` kHz `XTAL4X`).
- **Stock's likely reason:** Guess: stock queries live `OBJCLK` state during thermal-monitor initialization so boards whose devinit routes `UTILSCLK` from another OSM3 source report the active clock rate.
- **Suspect it when:** a Pascal board with active Thermal Monitor Table 1.0 entries and non-`XTAL4X` `UTILSCLK` devinit shows `utilsClkFreqKhz = 108_000` in `0x20808543` instead of its live `0x13718c` clock.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`PASCAL_UTILSCLK_KHZ`, `therm_monitors_info_tesla`, comment `stock divergence SD-4857`).
- **Status:** open.

## PMGR power policy

### SD-75 — GV100 class 0x29 SET uses initial host policy state

- **Stock**: 580.178.04 `nv-kernel.o_binary` `_nv053486rm` and `_nv053533rm` serialize live policy state and client counts. `_nv051580rm` and `_nv029968rm` resolve the logical GPIO function to its lowest registered pin. `_nv053694rm` and `_nv015719rm` account for violation clients.
- **nvdriver**: Encodes initial client counts and the PMGR PWM clock from the matched boot profile and computes violation references from ROM tails. Extended type-0 SETs require the host's nonzero ordered TGP envelope capped at 1,000,000 mW. Unsupported type-0 parameters, duplicate physical pins (SD-54), and conflicting PWM modes are refused. Other layouts use the existing V100 encoder.
- **Why**: Initial SET encoding has ROM data and no live RM policy graph.
- **Stock's likely reason**: Guess: serializing live objects supports policy updates and board-specific GPIO routing.
- **Suspect it when**: Policy counts differ after reconfiguration or an extended envelope or GPIO route refuses replay.
- **Code**: `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`pwr_policy`, `pwr_policy_gpio`, `visit_pmgr_gpio`).
- **Status**: Open. The full class 0x29 payload matches all three ROM-matched stock captures.

### SD-129: without GSP-RM the power source is AC until a client sets it
- **Stock:** `0x2080205a` returns the state at `Perf+0x8e0ec`. The start of Perf (`_nv050970rm`) sets AC on a desktop GPU
  and battery on a notebook GPU (`GPU+0x94c`). `0x2080205b` and power events of the board change it (`_nv050979rm`), and
  each change sets the utilization thresholds and the allowed P-states again.
- **nvdriver:** AC on every GPU without GSP-RM. `0x2080205b` changes the reply and nothing else, and the value stays when
  the GPU stops and starts again. No power event reaches it.
- **Why:** no notebook flag is read without GSP-RM, and only the GSP-RM route follows the ACPI power source.
- **Stock's likely reason:** guess: a notebook GPU starts with the lower limits and gets the higher ones when the system
  says that it is on AC.
- **Suspect it when:** NVML says AC for a Maxwell, Pascal or Volta notebook GPU on battery, or clocks do not change when the
  power cord is removed.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`GpuProps::on_battery`, comment `stock divergence SD-129`).
- **Status:** open.

### SD-186: the limits of the power inputs of a GV100 are kept by nvdriver's clock governor, without balancing
- **Stock:** the PMU evaluates the Power Policy rows. For each input limit (class 4) it takes limit / measured, scales
  the measured power of the core with it and uses the result as a limit of the core (`0x13926`); the lowest wins
  (`0x16c70`). A row with bit 0 of its byte 16 set requests no limit (`_nv013040rm` `0x2941de`, PMU `0x142e0`); on the
  ROMs read that is the 1,001 W row. A Quadro has 66 W for input 0 and 175 W for inputs 1 and 2, a Tesla V100 PCIe 66
  W and 240 W. A balance row, which only the Quadro has, moves a PWM duty toward the input with more room (`0x143a1`).
  On two Quadros under load, input 0 had 27.4 % of the total with stock and 21.6 % with nvdriver; that this row is the
  reason is inferred. Its nominal period on the ROMs read is 20 ms: the base period of the table header times the count
  of the row (`0x123d3`-`0x123f1`). A row that is late runs once, and the missed periods are skipped
  (`0x15de5`-`0x15e1b`). A new limit of the core goes a set part of the way to the request (`0x13fa4`-`0x13fea`), with
  the rows that stock sends down the whole way and up half of the rest. With an estimate of the power at a lower clock
  (`0x14f3b`) the PMU then searches down for the clock that fits (`0x13c2c`), and sends RM a message only if a limit
  has changed (`0x16d08`).
- **nvdriver:** the runtime tick reads the inputs from the power copy-out and turns each limit into the total at which
  the input would reach it: limit * total / measured. `PowerCapGovernor` holds the total to the lowest of these and
  the power limit. There is no filter like stock's and no balancing, so a Quadro is held at up to about 223 W under
  heavy load, where stock was seen at up to 241 W. A row counts only if it requests a limit and is in mW, its limits
  are in order, its maximum is at most 1,000 W and its rated value at least 25 W. Rows of class 5 are not applied:
  stock programs them into the power sensor as hardware thresholds, in mA on the ROMs read. NVML and hwmon still
  report the limit on the total, and the clock reason is SW Power Cap for an input too.
  If the runtime has no VBIOS image or cannot open its BIT P v2 data, and found no CPU-side INA3221, it caps the
  requested graphics clock at 555 MHz. When BIT P opens, the driver proceeds to power-table parsing.
- **Start of a load:** the cap acts after the first reading over a limit. Until the clock is low enough, a load can be
  above a limit for a short time. While a reading is over a limit and the clock can go lower, the next tick comes after
  50 ms, not 200 ms, with the same step for each tick (`TickPace`, `wants_fast_tick`). No start with a lowered clock was
  found in stock; it reacts sooner and goes down in one step. Before the ticks of 50 ms, in two card runs one of two
  Quadros read up to 192 W on inputs 1 and 2 and needed up to 1.7 s to get below 175 W. With a limit of 200 W on the
  total, the total of both cards stayed above 200 W for 1.5 to 1.9 s. A warm card started higher. The PMU was read about
  five times a second, so a shorter peak would not be seen.
- **Between loads:** a load-lowered cap stays at idle and rises at most one step per tick after 200 ms of GPU work
  (`BusyWatch`) with >10 W headroom (failed reads clear work; unreadable counter = full tick, rebase on recovery).
  Failed-read floors, thermal-only caps, and lower-lock caps still rise at idle. Stock's PMU raises its limit in a few
  20 ms periods at idle. A light load after a heavy one climbs back slower (up to 3.2 s at 200 W vs 2 s aim), and an
  idle waiter stays capped. While waiting at idle, no reason is reported (SD-136); idle clocks above the cap wait too.
- **Without a reading:** a reading counts only if it has the total and every input with a limit; if one of them is
  missing, the whole reading has failed. Stock's PMU does the same: one channel without a sample ends its policy pass,
  it keeps its last limits and reads again at the next due time of the rows (`0x15f07`, `0x15fe1`). The driver must have
  asked for the total (channel 0), and a total of 0 mW counts only if every watched input reads 0 too; the second check
  is nvdriver's own. An input at 0 mW is
  a sample and lowers nothing, as in stock: if a sensor cannot be read for a status reply, the PMU halts (`0x18fff`) and
  sends no 0. Only a channel that the PMU is told not to poll always reads 0 (`0x19055`). A limit on a channel that the
  VBIOS does not list for the PMU is not applied, and no reading waits for it. Log stage 22 names such an input, and one
  that the PMU does not poll, with a 1 at the end. Stock's policy pass would get an error for a channel that the VBIOS
  does not list (`0x19014`) and skip itself, so it applies no limit there either. The ROMs of two Quadro GV100 and a
  Tesla V100 PCIe have no such row. The mark comes from the VBIOS alone: while the CPU reads the total from an INA3221,
  or without power tables in the PMU, nothing checks the other inputs either. nvdriver may learn of a failed read only
  after 4 s, and the cap of the last reading says nothing about the next load. So a board with input limits then gets
  the lowest cap of the governor, the boot clock of 555 MHz, also while it is idle and if the PMU never gave a reading.
  A start that got no reading, including when the PMU is already dead or not ready before its power tables are due, does
  not raise the clock and seeds the governor at that floor. An idle clock set higher (`idle_pstate_gpc_khz` or a clock
  lock) follows at the next one-second step, in which the governor for idle clocks works. If BIT P v2 opens and gives
  no usable input limits, a board whose PMU is not asked for a reading keeps its clock, even if the PMU halts. The clock reason
  is SW Power Cap. An idle GPU has none, also if the cap lowers its clock. Until the failure is known, the last cap
  stays. No read is sent while a request that timed out (except the SD-219 pair) has no answer, including voltage or fan: that
  counts as a failed read at once. The driver reads again after 1, 2, 4 and at most 32 s, but only once all of them are
  answered; then the cap rises in the usual steps. A PMU that stays silent, is known to have halted or refused the power
  tables gets no request, and the cap stays until the runtime starts again. A halt that no earlier request has shown is
  seen after one power request, or at the next try if none may be sent. On a board without input limits, a tick without
  a reading keeps the cap of the last reading, within the target. If the power limit alone gives a lower cap (the
  estimate that a board without any power sensor uses), that one applies, so a lower limit still lowers the clock. It is
  not stored: with the limit back up the clock returns to the kept cap and no higher. A skipped read after a good one
  computes no estimate and stays where the clock is; after a failed one the estimate of the current limit applies to it
  too. With the next reading the cap goes on from there in the usual steps. A late voltage raise that was all that was
  missing still goes in one step. This needs a tick with a reading in the active clock mode, with a power limit, since
  the runtime started. A reading at the start or while the board is idle does not count for it. Before that only the
  estimate applies, and there is none at the default limit. If no reading comes back, the kept cap stays until the
  runtime starts again. It can be one that a thermal step or a clock lock set, and it stays after those end. After a
  start that missed its voltage raise, a tick has one deadline for all PMU waits (SD-47). A read that no longer fits is
  skipped and is not a failed one: after a good read the cap stays, and the next tick reads. On a board with input
  limits a failure from before still counts: then the cap is the lowest one, also in a tick that skips its read.
- **A late reply that is irregular**, with a wrong frame number or a bad checksum, still ends the wait for a power
  request that timed out, as in stock, where any matched reply does (`_nv052433rm` `0xa07689`). Only the voltage SET,
  the VF status and the group SETs of the thermal unit and the fan refuse it (SD-36, SD-107, SD-142). Such a reply is no
  reading: the next one counts only from a complete, regular reply of its own. The PMU's power task runs one command to
  its end before it takes the next (PMU image, `0x1661e`) and posts the reply last (`0x1644a`), so after a request's own
  reply it writes no more samples for it. That a frame with a bad checksum is the reply of the request that its sequence
  number names was not established.
- **A reply that never comes**, also one for the voltage or the fan, ends the PMU's power readings on any board until
  the runtime starts again, even if the PMU answers other requests. A board with input limits keeps the lowest cap for
  that time. Stock gives up only the request that got no reply (SD-36). Reading on would not help: the queue is a ring
  of 16 elements, and its tail stops at the oldest one without an answer. After 14 more requests, about 3 s of readings,
  it is full for everybody. Stock's queue does the same (`_nv013390rm` `0x573a1f`, `_nv013395rm` `0x573170`), and there
  too only the late reply gives the element back (`0xa076fa`). The rest of stock's RM was not searched for a way out.
  Stock's limits are kept in the PMU and do not depend on this queue.
- **Boards with a sensor that the CPU reads:** at each start the driver looks for an INA3221 on the GPU's I2C ports. If
  it finds one, the CPU reads the total there, and the input limits are not applied. Only with `v100_pmu_power=1` are
  they applied, in a tick where that read fails. If the PMU's read fails too, such a board does not get the lowest cap:
  it keeps the cap of the last reading, as above. On two Quadro GV100 and a Tesla V100 PCIe the search finds none. Which
  boards have one there is not known; the search starts with the ports of a V100-SXM2.
- **Why:** nvdriver does not run the PMU's policies. A total within its limit had 196 W on inputs 1 and 2 of a Quadro.
- **Stock's likely reason:** guess: the balancing lets the board use both inputs up to their limits at the same time.
- **Suspect it when:** a Quadro GV100 has a lower clock than under stock and SW Power Cap as the reason, although its
  power is well below the limit that `nvidia-smi` shows. Log stage 23 of the PMU power log names the input. Or the clock
  stays at 555 MHz under load and `nvidia-smi` shows no power: the kernel log says `no power reading from the PMU` (on
  an idle card this is about the clock of its next load), and stage 8 has the status of the failed read, or stage 4 if
  the start-up sent it. Or a board without input limits, or one whose total the CPU reads, keeps a low GPC clock under
  load, `nvidia-smi` shows SW Power Cap and no power, until the runtime starts again: the same stages have the status if
  the PMU reads the power. If the CPU reads the total from an INA3221, a failed read logs nothing, and the PMU is asked,
  and can log these stages, only with `v100_pmu_power=1`. 0x63 means that it was not sent, because an earlier request
  has no answer, and 0x80000000 that the reply was short, or that an irregular or rejected frame came during the call.
  If the driver could not read a row of a good reply, had not asked for channel 0, or got a total of 0 mW next to an
  input with power, stage 8 has the status of that and a 1 at the end.
- **Code:** `src/nvidia/src/gpu/thermal_power.rs` (`limit_with_input`, `tick_without_reading`),
  `src/nvidia/src/gpu/gv100_pmu_tables.rs` (`pwr_policy_input_limits`), `src/nvidia/src/gpu/pmu_fbq.rs`
  (`try_settle_timeouts`), `src/nvidia/kernel/pmu_bringup.rs` (`pmu_check_input_limits`, `pmu_power_read`,
  `pmu_power_read_blocked`, `pmu_power_record`, `startup_gpc_within_power_cap`), comments `stock divergence SD-186`.
- **Status:** open. Card runs on two Quadro GV100 and a Tesla V100 PCIe on 2026-12-24: from 3 s after the start of a
  load no reading was more than 0.4 W above a limit. No load came near the limit of input 0 or the Tesla's input limits.
  On 2026-12-25 a test build held back one reply for 10 s on the two Quadros under load: the clock stayed at the lowest
  cap until the reply came, and was back at 1,290 MHz 4 to 5 s later.

### SD-5183: The GV100 runtime worker polls for copy activity in P8

- **Stock:** On bridged Quadro GV100 NV4 and NV3, stock 580.196.07 restored full NVLink copy bandwidth from idle [O].
  The 580.178.04 Perf HAL includes the copy engines in the graphics-busy mask and monitors framebuffer busy separately
  (`_nv050376rm`, `_nv050377rm`, `_nv050379rm`) [A]. The stock wake trigger and delay were not recovered.
- **nvdriver:** The regular GV100 telemetry tick publishes whether a live user FIFO channel or NVLink peer session exists.
  In NVLink-capable P8 with that demand, the host runtime worker checks the raw GR/CE and FB busy counters at 1 ms
  intervals. The fast sampler reads the demand flag without taking an RM lock. Both counters are re-baselined after
  the regular tick has reset counters and finished its PMU requests. A strict increase starts the existing P0
  transition. A pending wake or the absence of demand restores the regular wait cadence.
- **Why:** User-mode submissions can ring the GPU directly. A hardware busy counter captures a copy that starts
  and finishes between host reads, including framebuffer activity on the peer.
- **Stock's likely reason:** Guess: A hardware-side activity signal can react without waiting for a host timer.
- **Suspect it when:** very short copies begin at the P8 clock, or an idle NVLink board wakes due to framebuffer activity.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs`, comment `stock divergence SD-5183`.
- **Status:** open.

### SD-189: the PMU's own power policies are not started on a GV100

- **Stock:** after the clock groups (unit 0x0d) and PERF LOAD, 580.178.04 sends PMGR LOAD (unit 0x18, function 2,
  `_nv051627rm` `0x94ea90`). The PMU then programs the power sensors and the hardware current limits, and on a 20 ms
  timer reads the sensors and evaluates the Power Policy rows that are due (PMU image tag 0x23, `0x12ae9`, `0x15c5b`).
  On a Quadro GV100 that includes the balance row: it moves the duty of a PWM (`0xe118`) to shift load between the
  power inputs (`0x143a1`). A Tesla V100 PCIe has no such row. The policies change no clock themselves: the PMU sends
  a message, and the RM sets its clock limits from it (`_nv050826rm` `0x8680f0`).
- **nvdriver:** does not send LOAD. If it reads the power through the PMU, it uploads the tables of these policies,
  because the readings need them. The clock governor keeps the limits (SD-186). Nothing balances the inputs, and the
  PWM pin stays low.
- **Why not LOAD alone:** its first evaluation looks for the GPC clock domain in the clock groups, which nvdriver
  sends only with `v100_power_balance=1` (SD-219), and without them ends in the PMU's error exit (`0x137b2` to
  `0x224ea`). LOAD itself may be answered OK before that. The
  policies cannot be started one by one: the balance row needs the rows of the input limits and of the core. The
  message queue must also be read all the time, or the PMU's power task blocks once the queue is full.
- **Why not from the CPU:** the chip refuses the write. On a Quadro GV100 `0xe118` kept its value, and the error
  record named the address and the data (`0x122120`, `0x122124`; code `0xbadf510c` in `0x12212c`).
- **Stock's likely reason:** guess: balancing lets the board use all inputs up to their limits at the same time.
- **Suspect it when:** input 0 of a Quadro GV100 stays at 21 to 22 % of the total under load, where stock has about 27
  %, and the clock is lower than under stock with SW Power Cap as the reason. Or a hardware current limit differs from
  stock's.
- **Not known:** what a tripped current limit does on the board; whether the domain group of the clock groups is
  enough for LOAD; and whether the error exit stops the PMU. If it does, nvdriver does not start it again.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`runtime_pmu_power_upload_groups`; `runtime_pmu_pmgr_init`, which
  would send LOAD, has no caller). **Status:** open.

### SD-230: the CPU reads the memory temperature of a GV100, not the PMU

- **Stock:** 580.178.04 gives the PMU a thermal device for the HBM2. The PMU asks each of the four stacks through a
  port in its first enabled memory partition and reports the hottest one (PMU `0x8b65`, `0x8c61`, `0x8623`: `0x11` to
  `0x903c9c`, then up to four times `0xf` to `0x903cb4`, `8` to `0x903cb8` and a read of `0x903cbc`, until bit 31 is
  clear). It holds a PMU mutex (`0x24`, waits up to 50 ms for it) and does the accesses in a critical section. A stack
  that does not answer halts the PMU (`0x86f3`, `0x8baf`). A stack without an enabled partition counts as 0 C. In the
  first 300 ms after its start the PMU can report 0 C without asking (`0x8641`, `0x8737`).
- **nvdriver:** the runtime worker does the same accesses once per tick (normally 200 ms, and 50 ms during a power
  downstep), takes no mutex and can be interrupted between them. When a stack does not answer there is no reading
  until the next tick. A stack without an enabled partition is left out. Without a reading the reply of `0x2080853b`
  leaves the memory channel out of its mask, and NVML reports the temperature as not supported.
  On Quadro GV100 and Tesla V100 PCIe 16 GiB, hwmon `temp3_input` serves the same startup and worker-tick
  readings in millidegrees Celsius. Startup readings are visible once the runtime signals readiness.
  They expire 2 s after acquisition and clear on a failed sample or when the worker session retires.
  Reading the attribute does not request a sample.
- **Why:** nvdriver sends the PMU only the GPU's own thermal device, so nothing in the PMU uses the port.
- **Stock's likely reason:** guess: the PMU's thermal and fan policies can use the value too.
- **Suspect it when:** the memory temperature jumps or disappears after the PMU has been given a thermal device for the
  HBM2 (class `0x10` to `0x13`): then both would use the port, and the worker's reading has to go.
- **Code:** `src/nvidia/src/gpu/hbm_temperature.rs`, `runtime_hbm_temperature` in
  `src/nvidia/kernel/pmu_bringup.rs`. **Status:** open.

### SD-231: the worker holds the memory of a GV100 at its temperature limit, once per tick

- **Stock:** 580.178.04 parses the VBIOS thermal policy table (`_nv013046rm` `0x2a1070`, `_nv013096rm` `0x2a0ea0`) and
  sends its rows to the PMU (`_nv014583rm` `0x8dc0a0`). Every 100 ms the PMU reads the hottest HBM2 stack and evaluates
  the memory row (85 C on a Tesla V100 PCIe, 95 C on a Quadro GV100; PMU `0x822d`, `0x8452`, `0x84b4`), filing a limit
  on the total power policy (`0x15615`, `0x156db`) without changing the memory clock: 5 W below measured power above
  the limit, 15 W below more than 1 C above, hold from 1 C below on, +5 W below that, and release about 5 C below.
  Recovery waits while a lower limit controls the policy. It steps or releases toward the policy maximum and
  remembers the memory row's own request (`0x8575`–`0x85d0`). Stock reports `SW_THERMAL` (`0x20`; PMU `0x15b83`, `_nv015017rm` `0x867210`, `_nv050849rm` `0x868b00`).
  The enforced limit query (`0x2080a61f`, semantic row, `_nv051506rm` `0x9979fe`–`0x997a42`) reports the PMU's
  arbitrated output, including reductions from the memory row.
- **nvdriver:** while active with temperature and power readings, the worker applies the memory row once per tick
  (normally 200 ms, and 50 ms during a power downstep) through `PowerCapGovernor` (555 MHz floor, `SW_POWER_CAP`
  `0x4`). The GPU die keeps its fixed thermal steps. The enforced limit query reports the user or board-default limit.
  The memory cap is applied inside the governor.
- **Why:** nvdriver sends the PMU neither the HBM2 thermal device (SD-230) nor a thermal policy.
- **Stock's likely reason:** guess: the PMU keeps regulating even if the host CPU is busy or stalled.
- **Suspect it when:** hot memory recovers slowly or stays above its limit on copy loads that need GPC below 555 MHz.
- **Code:** `ThermalPowerLimit`, `runtime_hbm_temp_and_limit` and `publish_vbios_limits_and_vf`. **Status:** open.

### SD-4926: `0x2080852b` thermal policy status omits PMU offload runtime counters and live throttling state
- **Stock:** `_nv058654rm` -> `_nv016271rm` -> `_nv016281rm` -> `_nv016278rm` runs a PMU `BOARDOBJGRP` status RPC when `PDB_PROP_PMU_THERM_POLICY_PMU_OFFLOAD` is set, populating `diagnostics` (`+0x0c..+0x114`), per-policy `violations` (`+0x08..+0x80`), live `dtc.level` (`+0x81`/`+0x90`), and live throttled `DTC_PWR::limitCurr` (`+0x84`) / `DOMGRP::limits` (`+0x84..+0x90`).
- **nvdriver:** `thermal_policy_status_for_gpu` implements the stock mask validation, constructed empty-group `OK` (`[0]=0xff`) vs unconstructed `INVALID_STATE`/`INVALID_ARGUMENT` ordering, entry stride (`0x114 + i * 0xa0`), live channel temperature `valueCurr` (`+0x04`), `DOMGRP` unthrottled `0xffff_ffff` limits, and `DTC_PWR` `powerPolicyIdx` (`_nv058837rm`), while leaving `diagnostics`, `violations`, and `dtc.level` at `0` and reporting `max_mw` as `DTC_PWR::limitCurr`.
- **Why:** pre-GSP GPUs do not run the stock PMU thermal-policy offload task (see SD-231 and SD-189).
- **Stock's likely reason:** the PMU task tracks thermal-policy violation timers and active DTC throttle levels in firmware.
- **Suspect it when:** a client reading `0x2080852b` during active thermal throttling expects non-zero violation times, non-zero `dtc.level`, or a stepped-down `limitCurr`.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`thermal_policy_status_for_gpu`), `src/nvidia/src/rmapi/gpu.rs` (`CMD_THERMAL_POLICY_GET_STATUS`). **Status:** open.

### SD-155: a power limit is refused on a GPU without a power governor
- **Stock:** `0x2080e61e` (`nvidia-smi -pl`) stores the limit and applies it (`_nv058597rm`, `_nv051704rm`). A limit
  outside the board's range gets 0x1f.
- **nvdriver:** without GSP-RM only the runtime engine of GV100 holds the GPU to the limit. On Maxwell, Pascal and Xavier,
  and on GV100 while no engine runs (`runtime_engines=0`), every limit and the reset (`0xffffffff`) get `NOT_SUPPORTED`
  (0x56), also outside the range. A refused request does not change the limit that the queries report.
- **Why:** an OK told the user of a limit that nothing enforced.
- **Stock's likely reason:** not applicable: stock has power control on these GPUs.
- **Suspect it when:** `nvidia-smi -pl` says "Changing power management limit is not supported for GPU" on a board where
  stock takes the limit.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`GpuFacts::has_power_governor`, comment `stock divergence SD-155`).
- **Status:** open. Add a chip to `has_power_governor` when it gets a governor.

### SD-163: power policy replies of a board without a limit or without a decoded table

- **Stock:** 580.178.04 answers `0x2080a618` and `0x2080a61c` from the VBIOS Power Policy Table and lists its
  policies also when the table names none of them (every index 0xff; a GTX 1080 image, `86.04.17.00.F8`: type 0x30,
  mask 0x1, one policy). On a GPU with an MXM structure (notebooks) the four platform limits are not bound to the
  policy of index 3. A control with a policy index answers 0x56 when the table has no policy there.
- **nvdriver:** on Maxwell, Pascal and GV100 it decodes table versions 2.x and 3.x, with stock's board fix-ups.
  - Minimum, rated and maximum of the board policy (index 1, else 8, else 3) are those of the table. The driver takes
    its own limits from the same policy, with the fix-up that replaces it on some V100 boards (100 to 300 W).
  - The platform limits are bound as on a board without an MXM structure. MXM is not detected.
  - A table is refused when its form was not checked: a 3.x header with another byte 12 than 0xff, a PWM power source
    other than a GPIO output, a policy channel that the power topology lacks, a board fix-up that is not reproduced.
    A board whose table is refused or not read gets only the board policy of index 1, with the driver's limits.
  - Without limits of its own as well (the common fallback is a V100's), it gets stock's reply without a table.
  - A board whose VBIOS names no limit gets that reply too: type 0, mask 0, every index 0xff. Byte 0x0c of
    `0x2080a61a` is 0xff; stock has 0 there without a table. With a version 0x1x table stock sets byte 1 of the first.
  - `0x2080a61d` and `0x2080a61f` answer every index with the limit in force, as before the table was decoded. When
    only the table has limits, that is the rated limit of its board policy; without both the answer is 0x56.
- **Why:** NVML reads the indices and the limits of the board policy, so one value has one source. A reply from an
  unchecked form, or with another board's words, would be a guess.
- **Stock's likely reason:** not known. The one policy of a table without an index holds 5001 W, which other images use
  as "no limit" (a guess).
- **Suspect it when:** a tool shows no policy, one policy or other platform limits than stock does on a Maxwell, Pascal
  or V100 board, mostly a notebook, or `0x2080a61d` answers an index for which stock answers 0x56.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`PwrPolicies`, `decode_pwr_policy_table`,
  `pmgr_pwr_policy_without_limit`), `src/nvidia/src/rmapi/gpu.rs` (`with_pwr_policies`).
- **Status:** open.

### SD-268: the power monitor measures only some channels, and a Tesla P100 lists ten channels

- **Stock:** on a Tesla P100 PCIe 16 GB (`10de:15f8`) 580.178.04 names ten channels in `0x2080a612`: 0 to 7, 10 and 11
  (mask 0xcff), with channel 0 selected. Observed in replies to `nvidia-smi`. `0x2080a613` gives the power, current,
  voltage and energy of each channel of `0x2080a612`, and at `+8` the power of the board. On a GTX 750 Ti the power
  channel is 2, and channels 0 and 2 had 1,317 mW. On a Tesla M10 (`10de:13bd`) stock 580.196.07 makes channels 0 and 1
  from two inputs of the INA3221, each with a slope and an offset of -460 mW, the board (channel 2) as their sum plus
  6,000 mW, and channel 3 as 0.8 of channel 0.
- **nvdriver:** legacy Maxwell/Pascal runtime activation (`runtime_engines=1`) decodes VBIOS Power Topology Table 1.0 or
  2.0 (`BIT 'P'` v2 slot `0x3c`) into `VBIOS_PWR_TOPOLOGY` and answers `0x2080a612` from that live table
  (`pmgr_pwr_monitor_info_for_gpu` -> `pmgr_pwr_monitor_info_with_topology`). `0x2080a613` answers with the same
  channels (`pmgr_pwr_monitor_status_for_gpu`): the power channel has the live power and energy. When the CPU or the
  GP104/GP106 LS PMU reads the INA3221 (both give each input's power, current and bus voltage),
  `VbiosPowerTopology::channel_power_mw` makes the power of the board and of the other channels from its inputs, as
  stock does. It knows sensor rows, estimates and sums of them with mode 0: in a table 1.0 the slope and offset act on
  the power, in a table 2.0 on the current, and the power is then the voltage times that current. An estimate is a fixed
  value of its row or one value for each of two P-states; for it the driver takes the P-state that `nvidia-smi` shows,
  where stock takes the performance level of its PMU. With any other row in the board's channel, or without a value that
  a row needs, the power is the plain sum of the inputs, and a channel that it cannot make is 0. A relationship of type 4
  (the loss of a voltage regulator, table 2.0) is in `0x2080a612` as in stock, but the driver cannot make the power of a
  channel that needs it; no board channel of the known VBIOS images does. The records of `0x2080a613` have no current and no voltage. The 2.0 arithmetic is checked offline only,
  not run on hardware. NVML asks for the mask of `0x2080a612` and reads the channel
  that its byte `+0x10` names, so both replies must come from one table. A Tesla P100 PCIe 16 GB (`10de:15f8`) without a
  live table (pre-activation, pool exhaustion, or absent/unreadable/unmodelled VBIOS table) gets
  `pmgr_pwr_monitor_info_gp100`: mask `0xcff` (channels 0..7, 10 and 11) and channel 0 selection, with the remaining
  offsets zero because the P100 per-channel calibration and relationship words were not recorded. The policies 3, 4, 7
  and 10 of its `0x2080a618` table name channels 3 and 4, which this mask holds. GV100 and the other, unrecorded GP100
  boards keep the GV100 three-channel fallback (0, 1 and 7, mask `0x83`). Without a live table `0x2080a613` has the same
  mask, with the worker's power and energy on channel 0 (SD-3278).
- **Why:** P100 stock's per-channel words beyond the recorded mask and channel-0 selection are not documented, and
  nvdriver does not run stock's PMU power monitor on a P100. NVML takes power limits from `0x2080a618` independently
  (`SD-163`).
- **Stock's likely reason:** stock decodes Power Topology Table 2.0 (`_nv013045rm`) and Power Policy Table from the
  same VBIOS image; that its PMU samples every channel is a guess (no closed-driver source
  was captured for it).
- **Suspect it when:** a tool reads P100 per-channel scaling or relationship words from `0x2080a612`, expects live
  draw or energy of a channel that nvdriver does not make, an unrecorded GP100 board or unmodelled VBIOS table takes
  the fallback, or pre-activation falls back before the table is published.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`pmgr_pwr_monitor_info`, `pmgr_pwr_monitor_info_gp100`,
  `pmgr_pwr_monitor_info_with_topology`, `pmgr_pwr_monitor_info_for_gpu`, `pmgr_pwr_monitor_status_for_gpu`,
  `try_read_prom_vbios_power_topology_into`, `VbiosPowerTopology::channel_power_mw`, `BoardPower::from_reading`),
  `src/nvidia/kernel/adapter_start.rs` (`poll_and_publish_board_power`, `board_power`), `src/nvidia/src/rmapi/gpu.rs`
  (`is_gp100_recorded_board`), `src/nvidia/kernel/rmapi_node.rs` (`VBIOS_PWR_TOPOLOGY`).
- **Status:** partially closed — legacy Maxwell/Pascal runtime activation with a Power Topology Table 1.0 or 2.0
  publishes VBIOS channels, and the recorded Tesla P100 PCIe 16 GB fallback now lists the stock ten-channel mask
  `0xcff` with channels 3 and 4 matching its power policies (offline 0-diff vs stock `580.178.04` captures verified on
  Tesla P4 GP104 and Tesla P40 GP102). Tesla P100 `10de:15f8` live hardware check, P100 per-channel words, and the
  P100 power producer remain open.

### SD-3278: GV100 and legacy Maxwell/Pascal energy counter (`0x2080a613`) integrates runtime worker power readings instead of reading PMU energy channels

- **Stock:** `0x2080a613` (`_nv058590rm` `0x956080` -> `_nv051683rm` `0x955d50`) reads the PMU's
  power monitor status through the power-channel provider (call at `0x955e0e`).
  Stock starts the PMGR task on GV100 (SD-189). On Quadro GV100 and Tesla V100 PCIe, live stock 580.178.04
  energy during five-second gaps across load changes differed from an integral using only the final power
  sample. Stock NVML reports increasing energy in millijoules while the GPU remains open.
- **nvdriver:** gives the same host estimate in mJ at `+0x01c` and `+0x030` of a channel record on GV100 and
  physical Maxwell/Pascal GPUs. The record starts at `0x204 * channel`, with the power channel that `0x2080a612`
  names; it is channel 0 when there is no decoded Power Topology Table. It uses valid power readings and
  monotonic time, bridges gaps up to one second by averaging their endpoints, and skips longer gaps.
  Startup uses its first measured power for the elapsed interval because NVML 580 treats zero mJ as unsupported.
  Concurrent opens and close/reopen within the same worker lifetime share a monotonic, saturating
  64-bit sum. A new worker or GPU removal resets it (and legacy Maxwell/Pascal runtime retirement resets it too).
  Virtual non-GV100 pre-GSP chips and non-Maxwell/Pascal physical GPUs keep their existing energy template.
- **Why:** nvdriver leaves the PMU `PMGR` power-monitor task unloaded on GV100 and legacy Maxwell/Pascal
  boards. The replacement GV100 COPY_OUT energy fields use the power at the next request for the elapsed
  interval. That calculation overcounts or undercounts load changes during gaps. PCIe GV100 hwmon leaves
  `energy1_input` absent.
- **Stock's likely reason:** guess: background sampling can account for power changes between host queries.
- **Suspect it when:** `nvmlDeviceGetTotalEnergyConsumption` or `NVML_FI_DEV_ENERGY` (`191`) lags
  behind stock during fast power spikes shorter than the worker tick, returns Not Supported while
  no board power reading is available, or restarts after the GPU runtime worker has been replaced.
- **Code:** `src/nvidia/src/gpu/thermal_power.rs` (`EnergyAccumulator`), `src/nvidia/src/rmapi/nvml_ctrl.rs`
  (`pmgr_pwr_monitor_status_with_energy`), `src/nvidia/src/rmapi/gpu.rs` (`GpuFacts::live_energy_mj`,
  `CMD_PMGR_PWR_MONITOR_GET_STATUS`), `src/nvidia/kernel/rmapi_node.rs` (`LIVE_ENERGY_MJ`,
  `add_live_energy_mj`, `reset_live_energy_mj`), `src/nvidia/kernel/pmu_bringup.rs`
  (`runtime_init_tick_aux`, `on_tick`), `src/nvidia/kernel/adapter_start.rs` (legacy runtime worker,
  comments `stock divergence SD-3278`).
- **Status:** open.

### SD-5352: the CPU runs the power counter of a GM107 without a sensor chip, and only while the runtime worker polls

- **Stock:** the PMU firmware of 580.178.04 sets the counter up (`0x10013`, `0x10057` and `0x10079` of its GM107 image) and
  gives it the factor (`0x202e8`) and the leakage (`0x202f4`) again when the voltage or the temperature changes. After an
  unload of stock the registers still hold these values.
- **nvdriver:** the runtime worker does it from the CPU, with the same arithmetic. It looks at the voltage and the
  temperature when it polls (every 200 ms). While the voltage changes, the counter keeps the old values until the next
  poll. At unload the worker puts back what the ten registers held before.
  It does this only if the VBIOS has a channel for the board power (GTX 750, GTX 750 Ti, Quadro K2200): the counter
  measures the GPU core. Laptop boards have no such channel, and neither driver shows a power for them.
- **Why:** nvdriver runs no PMU firmware on a GM107 for this.
- **Stock's likely reason:** guess: the PMU also uses the counter for its power limit, so it needs the values at once.
- **Suspect it when:** the power of a GM107 is wrong for a fraction of a second after a change of voltage, or a tool that
  reads `0x20330` after the unload of nvdriver finds that the counter does not run.
- **Code:** `src/nvidia/src/gpu/ba_power.rs` (`Meter`, comment `stock divergence SD-5352`),
  `src/nvidia/kernel/adapter_start.rs` (`start_ba_power`, `poll_ba_power`, `stop_ba_power`).
- **Status:** open. Seen on a GTX 750 Ti at idle only.

### SD-5141: Power Policy 2.0 (`0x2080a618`) keeps disabled `TOTAL_GPU` PFF words (`+0x40/+0x44`) zeroed instead of copying stock stack-union residue

- **Stock:** 580.178.04 `_nv000255rm` zeroes its stack-allocated `0x588`-byte `policyData` union
  once before the VBIOS Power Policy Table 2.0 entry loop (`0x29de68`), not per entry. When a
  Table 2.0 `PWR_POLICY_TOTAL_GPU` (`rm_type == 0x00`, class `1`) slot follows a slot that
  populated union storage at `r12+0x348..0x37c`, `_nv000255rm` never writes the disabled
  `TOTAL_GPU` Piecewise Frequency Floor (`pff`) fields (`bFlooringEnabled == 0`). `_nv053518rm`
  (`0x9831d3..0x98323f`) -> `_nv015785rm` (`0x981df5..0x981dfd`) then copies those stale
  stack-union words into the `TOTAL_GPU` `pff` sub-struct at slot-relative `+0x40`/`+0x44`
  (absolute `0x260 = 0x1000_0ccd`, `0x264 = 0x3` in Slot 2 on 4-die Tesla M10 `GM107`; note that
  slot-relative `+0x20`/`+0x24`, absolute `0x240`/`0x244`, are the separate integral-control words
  from `eo+35..+41` when `flags1 & 2 != 0`).
- **nvdriver:** the table reader keeps stock's one parameter block across entries, and stock's
  other carried words with it, but zeroes these two words of a Table 2.0 `PWR_POLICY_TOTAL_GPU`
  record (`+0x40..+0x48`, absolute `0x260`/`0x264` in Slot 2).
- **Why:** Reproducing stale stack-union carryover from an earlier VBIOS entry is undefined
  behavior and leaks bytes across unrelated policy union variants.
- **Stock's likely reason (guess):** `_nv000255rm` reuses one stack `policyData` union across
  parsed VBIOS entries and skips initializing the `TOTAL_GPU` `pff` fields in Table 2.0 when
  `bFlooringEnabled` is `0`, leaving prior entry bytes in shared union storage.
- **Suspect it when:** A byte-for-byte diff of `0x2080a618` against stock `580.x` shows non-zero
  words at `PWR_POLICY_TOTAL_GPU` (`rm_type == 0x00`) slot-relative `+0x40`/`+0x44` (e.g.,
  absolute `0x260`/`0x264` in Slot 2) matching union bytes from an earlier policy slot while PFF
  is disabled.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`decode_pwr_policy_table`, type 0 arm, comment
  `stock divergence SD-5141`).
- **Status:** open (intentional clean-room divergence).

## Linux hwmon observation

### SD-4987 — The RUSD hwmon observer runs only while sysfs reads are recent

- **Stock** 580.178.04 has no Linux hwmon observer. The shipped `nvidia.ko` symbol table has no hwmon registration
  imports or hwmon observer, and its `nv_procfs_add_gpu` exposes GPU information through procfs.
- **nvdriver** reads the RUSD buffer for Linux hwmon. The host observer stops when the provider is unavailable,
  polling is disabled, or five seconds elapse without a refresh-capable read. A read re-arms an available provider.
- **Why** Periodic host-side copies keep RUSD ages bounded during reads. Stopping the copies when idle avoids waking
  the CPU without a reader. GSP-RM buffer collection continues independently.
- **Stock's likely reason** Stock services its userspace telemetry through RM interfaces and does not need a hwmon cache.
- **Suspect it when** A read after inactivity briefly returns `ENODATA` while RUSD timestamps establish freshness.
- **Code** `kernel-open/nvidia/hwmon_adapter.c` (`nv_rs_hwmon_refresh`).
- **Status** Open.

## FIFO and PBDMA

### SD-5258: the GSP route checks the clients in FIFO_DISABLE_CHANNELS before sending it

- **Stock:** [S] 580.178.04 `kernel_fifo_ctrl.c:747-783` refuses a non-kernel caller's non-null
  `pRunlistPreemptEvent` with `NV_ERR_INSUFFICIENT_PERMISSIONS`. On a GSP client it otherwise calls
  `NV_RM_RPC_CONTROL`. That handler does not check the count or the listed clients. A null event
  selects synchronous preemption (`ctrl2080fifo.h:310-355`).
- **nvdriver:** On every GPU using `gsp_route`, including GMC, the native inline subdevice request
  gets the same user event check. A kernel event gives `NV_ERR_NOT_SUPPORTED`. With a null event,
  more than 64 channels gives `NV_ERR_INVALID_ARGUMENT`. For a user request each listed client needs
  a live root on this GPU belonging to the same file owner or the calling process, else
  `NV_ERR_INSUFFICIENT_PERMISSIONS`. The process counts only if it made that root itself. A kernel caller may name other clients. A transport error
  gives `NV_ERR_INVALID_STATE` without a host retry. A lost reply leaves the channel state unknown.
- **Why:** The route cannot translate a host kernel event into a GSP event. Both arrays have 64
  entries. Firmware checks are unknown. Guess: firmware could read past the block or let one
  process stop, restart or rewind another's channels.
- **Stock's likely reason:** Guess: CPU-RM leaves list validation to the physical RM that owns the channels.
- **Suspect it when:** An event or client list gives 0x1b, a kernel event gives 0x56, a bad size or
  excessive count gives 0x1f, or a transport failure gives 0x40. With mapped eviction enabled
  (SD-243, off by default), a memory move can send a restart for a channel the application disabled.
  The driver does not track application stops. Guess: the restart could clear the application's stop.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`pre_for_file`, comment `stock divergence SD-5258`),
  `src/nvidia/kernel/ga10x_objects.rs` (`set_space_running`).
- **Status:** open. Host route test with mock 580 replies. Not run on hardware or 615/620 firmware.

### SD-80: a PBDMA count readback that is a PRI error addresses no PBDMA

- **Stock:** `KernelFifo+0x288` returns `0x2004 & 0xff` before the engine list exists (`_nv040335rm`, 580.178.04
  `0x0668b860`), so a PRI-error readback such as `0xbadf_5040` gives a count of `0x40`. GM107 and GM108 bind
  `_nv040334rm`, a constant 2. `_nv028346rm`/`_nv027909rm` access a PBDMA only below the count.
- **nvdriver:** `fifo::init::clear_pending_pbdma_interrupts` uses the constant 2 on GM107 and GM108 too. On the other
  chips it reads `0x2004`: a PRI-fault word addresses no PBDMA, and a count above 16 is capped at 16
  (`mmu::engine_discovery` refuses above 16). The walk also stops at a PBDMA whose `INTR_0` word is a PRI fault.
  If only `INTR_1` is a PRI fault, it is not written back and the walk goes on. At runtime on GV100,
  `gv100_irq_service::StormGuardedServicer::thread_service_into_with_sink` retries a PRI-fault word once via
  `read_non_pri_fault` across `PFIFO_INTR_0`, `PFIFO_INTR_RUNLIST`, `PFIFO_INTR_PBDMA_ID`, `NV_PPBDMA_INTR_0/1`,
  `BIND`/`SCHED`/`CHSW`/`LB`, and `FECS_CURRENT_CTX`, then refuses a persistent fault word without recording or
  writing it back (leaving a persistent `FECS_CURRENT_CTX` fault as `0` instance on a real timeout). Stock's local
  accessors (`_nv027911rm`, `_nv028348rm`, `_nv028215rm`) do not test the words.
  A checked initial drain and a later poll rearm use the remaining active mask, so quarantining PFIFO preserves PGRAPH.
- **Why:** the low byte of an error word is part of the error code, not a count; a walk of `0x40` or `0xff` units would
  read and write back error words at registers that may not exist, and at runtime a fault word such as `0xbadf_130a`
  would otherwise look like a fatal PBDMA interrupt (Xid 32) or context-switch timeout (Xid 8).
- **Stock's likely reason:** guess: stock never expects this register read to fail.
- **Suspect it when:** a chip's `0x2004` readback is a PRI-fault word and the PBDMA interrupt clear touches no unit,
  more than 16 PBDMAs exist and units above 15 are not cleared, or a persistently unreadable PFIFO status register
  is quarantined by the storm breaker instead of written back.
- **Code:** `src/nvidia/src/fifo/init.rs` (`clear_pending_pbdma_interrupts`), `src/nvidia/src/gpu/gv100_irq_service.rs`
  (`read_non_pri_fault`, `StormGuardedServicer::thread_service_into_with_sink`) and
  `src/nvidia/kernel/rmapi_engine.rs` (`live_irq_unmask`).
- **Status:** open.

### SD-3462: unread faults of a stopped channel are dropped when the channel starts again

- **Stock**: `nvidia-uvm` 580.178.04 has no such step. It serves each replayable fault of a registered channel, also if that
  channel was stopped and started again after the fault.
- **nvdriver**: on GV100, when a channel starts again after a confirmed stop, its unread packets are taken out of the
  buffer. One that `nvidia-uvm` would first try to serve (a missing page or page table, or an access that the page does
  not allow) is dropped with a kernel log note of the count, also if its address was wrong. A fatal
  one is reported without a channel.
- **Why**: a packet names only the channel, not its run. Served later, a fatal one would stop the new run for a fault of the
  old one. The stopped run no longer needs its pages, and the new run faults again on a page that it needs.
- **Stock's likely reason**: Guess: serving such a fault maps a page and does no harm, so stock does not tell the runs apart.
- **Suspect it when**: after a restart of a channel, the kernel log has the note `49520006`, or a bad access of the
  stopped run that was still unread has no Xid 31.
- **Code**: `src/nvidia/kernel/rmapi_engine.rs` (`end_mmu_faults`),
  `src/nvidia/src/uvm/replayable_faults.rs` (`end_unread_ring_inst`).
- **Status**: Open. Host tests only; not run on a card.

### SD-3312: a channel group is copied only in its own client, and a copy gets its legacy shares later

- **Stock**: `kchangrpapiCopyConstruct_IMPL` (`_nv039886rm`) makes the copy of a channel group a reference to the same
  group. The copy can be in another client and below any parent. Each handle of a legacy group (channels without a
  context share) has its own references to the two legacy shares, made with the copy or when the group becomes a legacy
  group (`kchangrpapiSetLegacyMode_IMPL`).
- **nvdriver**: a copy is a reference to the same group too. But a copy into another client, or not below a device of the
  group's GPU, is refused (`NOT_SUPPORTED`). The first channel without a share under a handle makes the two legacy shares
  of that handle, so RM generates other handle numbers.
- **Why**: a group of several clients is not built yet, and a refusal is better than an OK for a copy that does not work.
  The later shares keep the copy itself free of a step that can fail for lack of room.
- **Stock's likely reason**: Guess: MPS needs channels of several clients in one group.
- **Suspect it when**: a program copies a channel group (class `a06c`) and gets `NOT_SUPPORTED`, or it expects a certain
  number for a handle that RM generates after such a copy.
- **Code**: `src/nvidia/src/rmapi/node.rs` (`copy_channel_group`), `src/nvidia/src/rmapi/channel.rs` (`channel_alloc`).
- **Status**: Open. Compared with an offline run of stock's code; not run on a card.

### SD-3868: a GV100 refuses the TPC partition mode (`0x00801108`)

- **Stock**: `_nv022242rm` passes the mode to the graphics context of the channel group. It stays pending until the
  context is loaded (`_nv031756rm`). Then stock patches `0x405b2c` and `0x405b30` for each subcontext.
- **nvdriver**: answers `NOT_SUPPORTED` and keeps no mode. `tpc_partition.rs` has stock's algorithm, but nothing calls it.
- **Why**: no patch buffer of a live context can take these writes yet, and an OK would report work that was not done.
- **Stock's likely reason**: Guess: the clients of an MPS server share the TPCs of one channel group.
- **Suspect it when**: `nvidia-cuda-mps-server` logs `Failed to start : operation not supported` on a V100 (#2570).
- **Code**: `src/nvidia/src/rmapi/ctrl_ext5.rs` (`CMD_DEV_FIFO_1108`), `src/nvidia/src/gpu/tpc_partition.rs`.
- **Status**: Open. Compared with an offline run of stock's code; not run on a card.

### SD-169: the SM errors of a stopped context go through a table, and some are not kept

- **Stock:** the interrupt writes each SM that a TPC names into the one record of the channel group (`_nv033790rm`,
  `_nv056697rm`), also for an event that is not fatal. The registers come from `_nv032533rm` (GV100) and `_nv032531rm`
  (GP102 to GP108).
- **nvdriver:** the interrupt puts an SM with a fatal error into a table for each GPU (96 entries, by instance block).
  The recovery moves the entries of each channel into the group, and does it again after it has cleared the engine. It
  merges by the time of the captures, so the first warp error and the last report masks are the same as in stock's
  record. These errors are not kept:
  - an SM without a fatal error;
  - the oldest error of a full table, or an error of a recovery without memory (log line `bringup note 49520005`);
  - an error that comes after the recovery, or that the interrupt writes at the moment when the recovery collects it;
  - an error of a new channel between the stamp of the interrupt and its read of the context.
- **A late entry** of a channel that is free already keeps its place until a channel starts on the same instance block,
  until the engine starts again, or until a full table needs the place. The block that was freed last is used first.
  No later channel gets the error.
- **Why:** the interrupt holds no lock and cannot reach the groups of the RM API.
- **Stock's likely reason:** guess: its interrupt service holds the lock of the GPU, so the group is there.
- **Suspect it when:** a debugger shows no error, or fewer SMs than on stock, after an exception.
- **Code:** `src/nvidia/src/gpu/sm_errors.rs`, comment `stock divergence SD-169`; `src/nvidia/src/rmapi/channel.rs`
  (`keep_sm_error`).
- **Status:** open. Nothing reads the errors yet.

### SD-160: the CE scrubber's `GP_PUT` goes through the BAR0 window when USERD is not in the BAR1 window, or past Ada

- **Stock:** the scrubber's channel (`CeUtils`, 580.178.04 and 620.85.02) keeps its USERD in video memory by default
  (`_memUtilsAllocateUserD`, `NV_REG_STR_RM_INST_LOC_USERD_DEFAULT`, `mem_utils_gm107.c:1168` in 580.178.04, `:1052`
  in 620.85.02), mapped once through BAR1 (`_memUtilsMapUserd_GM107`). Each submit (`channelFillGpFifo`,
  `channel_utils.c:523-531` / `:519-527`) writes `GP_PUT` there with one `MEM_WR32`, flushes the write-combine buffer
  and rings the doorbell: nothing is read, and no FB flush is written. On Hopper and later, 580.178.04 flushes video
  memory before a BAR0 doorbell (`kbusFlushPcieForBar0Doorbell_GH100`, `channel_utils.c:537`; a stub before Hopper).
- **nvdriver:** USERD comes from the BAR1 page-table window when it has a free page (`alloc_userd`), and on Turing,
  Ampere and Ada `GP_PUT` is written there the stock way. With `gsp_bar2_window=3` (SD-2320) the page comes from the part
  of the BAR1 window below the BAR2 window. Otherwise (no window, no free page in it, or Hopper and later)
  `GP_PUT` goes through the BAR0 window (`NV_PRAMIN`), is read back, and an FB flush (`NV_UFLUSH_FB_FLUSH`, or the
  chip's flush) is written and polled before the doorbell.
- **Why:** the BAR0 window is the only CPU path to that page then. The read back and the flush are the ordering this
  path had before it was measured; for the BAR0 window stock itself flushes video memory with a read of `NV_PRAMIN`
  (`kbusFlushSingle_GV100`, `BUS_FLUSH_VIDEO_MEMORY_VIA_PRAMIN_WINDOW`). On Hopper and later the BAR1 write is not yet
  tried with stock's flush before the doorbell.
- **Stock's likely reason:** not applicable: stock always has its BAR1 mapping of USERD (or, with BAR access blocked,
  shadow buffers it copies through GSP DMA).
- **Suspect it when:** the kernel log says `CE scrubber USERD outside the BAR1 window` and video-memory frees
  (`NV_ESC_RM_FREE` of a VIDHEAP allocation) cost about 15 us more than stock over Thunderbolt (five uncached reads per
  scrub submit instead of none); or, on the BAR1 path, a scrub push that the CE never starts (a scrub timeout, the
  scrubber retired) on a chip whose BAR1 writes reach video memory after the BAR0 doorbell.
- **Code:** `src/nvidia/kernel/ga10x_scrub.rs` (`publish_gp_put`, `alloc_userd`, comments `stock divergence SD-160`).
- **Status:** open.

## VBIOS BIT token admission

### SD-3222: GP104 virtual-strap reader rejects narrow, indexed, and VGA virtual-register descriptors

- **Stock:** 580.178.04 `_nv000919rm` handles 32-bit BAR0 (`(1, 2)`), zero-returning selectors, and narrow (8/16-bit), indexed, and VGA virtual-register descriptors when decoding BIT Virtual strap fields.
- **nvdriver:** `read_strap` implements 32-bit BAR0 reads (with the `_nv029027rm`/`_nv029045rm` JTAG status read before FUSE addresses `0x21001..0x22000`) and the selectors that return `0` in `_nv000919rm`, and returns `NOT_SUPPORTED` for narrow, indexed, and VGA virtual-register descriptors.
- **Why:** GP104 VBIOS strap tables use 32-bit BAR0/FUSE descriptors; narrow, indexed, and VGA virtual-register paths are not needed on GP104 and failing closed avoids misreading an unsupported descriptor.
- **Stock's likely reason:** `_nv000919rm` is shared across older GPU families whose VBIOS virtual-register tables used narrow/indexed/VGA descriptors.
- **Suspect it when:** a GP104 VBIOS uses a non-32-bit, indexed, or VGA virtual-register descriptor in BIT `V` and `gp104_ram_type` returns `NOT_SUPPORTED`.
- **Code:** `src/nvidia/src/gpu/rom_bit/gp104_ram.rs` (`read_strap`), comment `stock divergence SD-3222`.
- **Status:** open.

### SD-3368: GP104 startup framebuffer probe omits stock JTAG-asserted diagnostic log

- **Stock:** 580.178.04 `_nv029045rm` logs an assertion (`0x8e`) when `0x1373a0` bit 3 is clear (JTAG asserted) during fuse reads and continues reading the fuse.
- **nvdriver:** `DevinitIo::jtag_asserted` returns `Ok(())` without emitting a diagnostic note because `DevinitIo` wraps only `LockedGpuRegisters` and carries no `Notes` sink. **Why:** Keeps `DevinitIo` lightweight across all devinit/PMU callers while preserving stock's non-fatal fuse-read continuation. **Stock's likely reason:** Stock logs the assertion through its global `NV_PRINTF`/assertion sink to aid bring-up diagnostics while continuing the fuse read. **Suspect it when:** a GP104 with JTAG asserted boots through `gp104_framebuffer_facts` without logging a `0x8e` diagnostic note.
- **Code:** `src/nvidia/kernel/devinit_bringup.rs` (`DevinitIo::jtag_asserted`), comment `stock divergence SD-3368`. **Status:** open.

### SD-87 — BIT directory entries with `data_ptr == 0` are skipped

- **Stock**: 580.178.04 `nv-kernel.o_binary` `_nv037435rm` (`0x262690..0x2626a8`) passes a token's raw `data_ptr` straight to `_nv060179rm` -> `_nv000068rm` (`0x24d519..0x24d54e`), which checks `data_ptr + packed_size <= image_size` without testing `data_ptr == 0`.
- **nvdriver**: Shared `BitDirHeader::find_token` skips a matching entry with `data_ptr == 0` when selecting a payload for a VBIOS slice or a checked PROM consumer. **Why**: Offset `0` of every PCI option ROM is the `0x55 0xaa` ROM header, never a valid BIT token payload; rejecting `0` prevents a zeroed/unpopulated directory pointer from aliasing the ROM header. **Stock's likely reason**: The VBIOS builder is expected to supply a populated pointer. **Suspect it when**: A synthetic or corrupted ROM places a BIT token payload at image offset `0` and both slice and PROM parsers skip it.
- **Code**: `src/nvidia/src/gpu/rom_bit.rs` (`BitDirHeader::find_token`, comment `Stock divergence SD-87`). **Status**: Open.

### SD-86 — BIT admission requires the full declared token payload

- **Stock**: `_nv037435rm` chooses an unpack format by token size. `_nv000068rm` checks the packed size of that format against the image end.
- **nvdriver**: `BitDirHeader::find_token` requires the whole declared span to fit. This treats an incomplete declaration as malformed even when the requested slot fits. **Stock's likely reason**: The format reader only needs the bytes it decodes. **Suspect it when**: A usable prefix of a truncated BIT token is skipped. **Code**: `src/nvidia/src/gpu/rom_bit.rs` (`BitDirHeader::find_token`). **Status**: Open.
- **GV100 thermal selection**: Applies SD-86 and SD-87 to the last matching P v2 entry. Stock updates the thermal fields only after unpack succeeds and retains earlier fields after a failed unpack. A later token read can replace the directory status. The thermal view rejects an inadmissible final P v2 payload so it cannot expose pointers from an earlier entry. Other checked BIT consumers retain their existing search for a usable entry.

### SD-157: the clock tables of Maxwell and Pascal are answered in the form of newer boards
- **Stock:** on GM107 `0x2080a0a7` gives version `0x20`. NVML then takes the maximum and the supported
  clocks from `0x2080a060`, `0x2080a06b`, `0x2080a0a0` and `0x2080a0be`, the applications clocks from `0x2080a026`, and
  asks for the doubled clocks GPC2CLK and SYS2CLK that `0x20809064` names.
- **nvdriver, GM107 whose clock tables were read:** these controls and `0x20809001`, `0x20809004`, `0x20809040`,
  `0x2080a097`, `0x2080a079` and `0x20809029` answer in stock's form, all together. The clocks come from the VBIOS: P-state table 4.0
  (memory clock), BOOST 1.1 and CSTEP 1.0 (graphics and video), Virtual P-state 1.0 (rated and boost clock). These words
  still differ:
  - `0x2080a06b`: the voltages of GPC2CLK and the ranges of the clock offsets are 0.
  - `0x2080a06b` and `0x2080a026`: the domains `0x40`, `0x4000`, `0x10000` and `0x80000`, and in `0x2080a026` also `0x2000`
    and `0x100000`, have the clock 0.
  - `0x2080a026` word 8: bits 5 and 6 (PCIe) and bits 16 to 19 are 0. The source of bits 16 to 19 is not known.
  - `0x2080a060`: word 0 is `0x27` (Tesla M10: `0x37`), word `0xc` is `0xa` (stock 3, Tesla M10 1), and word `0x14`, the
    voltage rails, is 0 (stock 5). Bit `0x40` of word `0x10` is not set (set on stock's desktop boards). On a board with
    P5, word 8 has only the virtual P-states `0x200`, `0x400` and `0x800`; stock names more.
  - `0x2080a0be`: the voltages of the steps are 0.
  - `0x2080a097`: word `0x48c` is 1. Stock's word was not seen on GM107.
  - `0x20809001` has no display clocks: `0xdd030` and `0x9d010`, as on a Tesla M10. Stock on a Quadro K1200 has `0xdd7f0`
    and `0x9d050`. CUDA looks there only for the graphics and the memory clock.
  - `0x20809004` still takes the plain clocks (GPCCLK and others), which stock refuses. NVML does not ask for them.
  - `0x20809019`, `0x2080901a`, `0x2080a0a4`, `0x2080a0a6` and `0x2080a0a8` keep the newer form. NVML does not send them after
    version `0x20` (Tesla M10).
  - The flags word of `0x2080a0a7` is made by a rule that fits all replies seen. The stock code for it was not found.
- **nvdriver, all other boards:** version `0x30`, so NVML uses `0x2080a0a8`, `0x2080a0a4` and `0x2080a0a6`. This is also the
  answer of a GM107 when one table was not read or has an unknown form (the images of Quadro M620 and M1200 looked at
  have one more range in the CSTEP table). The rated and the boost clock come from the
  VBIOS. Max Customer Boost shows N/A on GM107 when the VBIOS names no virtual P-state for it, and else the boost clock.
  On GM107 and on GP102 to GP108 the maximum clocks come from the VBIOS as in stock, but on GP102 to GP108 they are not
  cut at the end of the voltage curve, which the PMU calculates. On GM108 and GM20x, and when the tables have another
  form, Max Clocks shows the boost clock and a constant for video (1372 MHz). `0x800` gives the clock of `0x200`: the
  same on all GM107 and GM108 images looked at, different on 5 of 289 GM20x images.
- **Why:** the controls depend on each other. They must change together, and only GM107 was compared with stock.
- **Stock's likely reason:** guess: the P-state table of these boards (4.0) has no clock ranges.
- **Suspect it when:** `nvidia-smi -q` shows other Max Clocks, Applications Clocks or Supported Clocks on a Maxwell or
  Pascal board, or a Max Customer Boost on a Maxwell board, or when
  CUDA gives error 500 for the clock rate.
- **Code:** `src/nvidia/src/rmapi/gm107_clocks.rs`; `read_prom_gm107_clocks`, `vpstate_v10_khz`, `max_clocks_gm107`,
  `max_clocks_gp10x`, `read_prom_no_customer_boost` and `perf_pstates_info` in `src/nvidia/src/rmapi/nvml_ctrl.rs`;
  `gm107_clock_table` and `CMD_PERF_GET_VIRTUAL_PSTATE_INFO` in `src/nvidia/src/rmapi/gpu.rs`;
  `publish_vbios_gm107_clocks` in `src/nvidia/kernel/rmapi_node.rs`.
- **Status:** open.

### SD-137: the boost query `0x2080a084` reports auto boost when no VBIOS data was read
- **Stock:** `_nv058403rm` returns what the start of the GPU took from the VBIOS (`_nv000268rm`, `_nv000208rm`, and a
  board list on GM107 and GP102). A client's own setting can change byte 2, and the registry key
  `RMForceLockedClocksMode` bytes 1 and 2.
- **nvdriver:** Maxwell, Pascal and GV100 return the same VBIOS data, read at activation. Before that, or when the read
  gave no such data, the answer is `0x01000001`: auto boost supported and on. The client's setting (`0x2080a085`) is
  refused, and the registry key is not read.
- **Why:** `0x01000001` was the answer for every board before.
- **Stock's likely reason:** not applicable: stock does not start a GPU without its VBIOS.
- **Suspect it when:** `nvidia-smi -q` shows Auto Boost or Applications Clocks on a board where stock shows N/A.
- **Code:** `read_prom_boost_caps` in `src/nvidia/src/rmapi/nvml_ctrl.rs`, `read_vbios_facts` in
  `src/nvidia/kernel/rmapi_node.rs`, `CMD_PERF_GET_CAPS` in `src/nvidia/src/rmapi/gpu.rs`.
- **Status:** open.

### SD-158: the clock steps of GV100 and of a Tesla P100 are fixed values, and an application clock is refused
- **Stock:** `_nv057526rm` (`0x2080901a`) takes the top clock of each domain from the clock programs of the VBIOS
  (`_nv012515rm`, `_nv012729rm`). `_nv058556rm` (`0x2080e0a6`) sets the clocks of a virtual P-state, which
  `nvidia-smi -ac` and `-rac` use.
- **nvdriver:** on GV100 the top is 1912 MHz for GPC, and 95, 93 and 90 % of it for XBAR, SYS and NVD. Only the memory
  clock comes from the VBIOS of the board, with the factory offset if the VBIOS has one. Without VBIOS clocks the
  answer is `NOT_SUPPORTED`. The domain at position 8 has steps on a Titan V (1, 2 and 3), but gets `NOT_SUPPORTED` on
  every board. On a Tesla P100 PCIe 16 GB (`10de:15f8`) only position 0 (GPC2CLK, twice the GPC clock) has steps, the
  150 that stock gave, up to 3822 MHz; the other positions and the other GP100 boards get `NOT_SUPPORTED`.
  On Tesla P40/P4 (`VbiosTeslaClocks`) all nine domains are decoded directly from VBIOS Clock Programming Table 1.0
  (`BIT 'C'` v2 `+0x0c`), answering NAFLL 2x grids and discrete table entries while returning `NOT_SUPPORTED` for fixed
  domains (`5`, `6`) and `INVALID_ARGUMENT` for indices `>= 9`; boards without a decoded table keep `NOT_SUPPORTED`.
  `0x2080e0a6` always gives `NOT_SUPPORTED` on GV100, P100, and Tesla P40/P4.
- **Why:** all nine GV100 images that we have (V100, Titan V, Quadro GV100) hold the same four values. `0x20809019`
  gives the clock domains of a V100 on every GV100 board, so position 8 has the V100 answer too. No program was found
  that asks for it. The P100 steps were recorded on two boards, with the same answer; only position 0 was asked for.
  Nothing in nvdriver applies an application clock, so OK would be false.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** `nvidia-smi -q -d SUPPORTED_CLOCKS` differs from stock on a GV100 board or a P100 with
  other clock programs, or `nvidia-smi -ac` or `-rac` says that this is not supported on a V100 or a P100.
- **Code:** `src/nvidia/src/rmapi/gv100_clock_steps.rs`, `CMD_PERF_E0_E0A6` in `src/nvidia/src/rmapi/gpu.rs`.
- **Status:** open.

### SD-236: GV100 A8 reports the ROM limit in both programmable clock fields

- **Stock:** `_nv050866rm` (`0x8a5454..0x8a5622`) clamps the second programmable limit in `0x2080a0a8` against the live clock program.
- **nvdriver:** uses the VBIOS limit for both programmable fields. Fixed clocks keep zero in the second field. NVML's P0/P2 results read the first field.
- **Why:** the query path has the VBIOS values but has no live program ceiling for each domain.
- **Stock's likely reason:** guess: internal clients need both the board limit and the ceiling of the live clock program.
- **Suspect it when:** a raw second limit is higher than stock's on a GV100 with a lower live program ceiling.
- **Code:** `perf_pstates_gv100` in `src/nvidia/src/rmapi/nvml_ctrl.rs` (stock divergence SD-236).
- **Status:** open.

### SD-178: the SMs of a GV100 are not numbered in stock's order

- **Stock:** 580.178.04 `_nv033220rm` takes for each SM id the TPC that keeps the load between the GPCs and the PES
  units even. On a Tesla V100 with 40 TPCs it writes `0x40201000` to `0x405b60` and `0x12` to `0x504e08`
  (`reports/original-mmiotrace-b3-first/b3-bar0.txt`, lines 170677 and 170564). `0x405b60..` and `0x405ba0..` take
  the TPC number that counts through the PES units; the TPC and GPC registers take the register index.
- **nvdriver:** `program_cwd_floorsweep` counts the TPCs of GPC 0, then those of GPC 1, and so on: `0x03020100` and
  `1` in the same registers. It uses the register index in all of them. `gr_init.rs` calculates stock's order, but
  nothing writes it. `0x2080121b` and `0x2080120f` report the numbers that nvdriver wrote.
- **Why:** not a decision. The controls have to agree with the hardware until the hardware gets stock's order.
- **Stock's likely reason:** inferred: work that does not fill the GPU is spread over the GPCs.
- **Suspect it when:** an SM number on a GV100 names another GPC or TPC than with stock, or a load that is smaller
  than the GPU is slower than with stock.
- **Code:** `src/nvidia/src/gpu/gr_golden.rs` (`cwd_sm_order`, `program_cwd_floorsweep`),
  `src/nvidia/src/rmapi/gpu.rs` (`gr_global_sm_order_gv100`,
  `gr_sm_to_gpc_tpc`), comments `stock divergence SD-178`.
- **Status:** open. The effect on speed was not measured.

### SD-151: the PMU table walk checks only the rows of the application it looks for

- **Stock:** 580.178.04 `_nv037435rm` checks the descriptor header of every row of an application it knows, whatever the
  target (`0x262178`, `0x2621c8`): the first word must be readable; a header with bit 0 clear needs a descriptor size of
  0x30 in the table header; one with bit 0 set needs a version from 1 to 6 and a size that fits it. For target 1 it then
  reads the descriptor, of devinit only in version 1 (`0x26394d`, `0x263ae1`). Any failure ends the walk with an error.
  It does not check the sizes in the descriptor.
- **nvdriver:** reads the image behind every row of the application it looks for with target 1 and returns the first
  error. It does not read other rows or the table's descriptor size. It refuses three things stock lets pass: a stored
  size of 0, an odd first word (stock's versioned header), and code or data that ends past the ROM.
- **Why:** each lookup needs one application, and a bad size would read past the ROM. The eight GV100 ROMs we have list
  each application once, and both images parse in all of them.
- **Stock's likely reason:** guess: it fills one record for all applications while it walks.
- **Suspect it when:** a cold start works here with a ROM that stock refuses, or fails here with one that stock takes.
- **Code:** `src/nvidia/src/gpu/vbios_devinit.rs` (`find_pmu_ucode`), comment `stock divergence SD-151`.
- **Status:** open.

## System memory allocation

### SD-162: the RM API holds system memory up to 7/8 of RAM
- **Stock:** 580.178.04 has no budget for `NV01_MEMORY_SYSTEM` (0x3e) pages. `nv_alloc_pages` (`kernel-open/nvidia/nv.c`)
  calls `nv_alloc_system_pages` (`nv-vm.c:482-537`), which asks the page allocator for one page or chunk after another
  with `NV_GFP_KERNEL | __GFP_RETRY_MAYFAIL` (`nv_compute_gfp_mask`, `nv-vm.c:231-276`) and returns `NV_ERR_NO_MEMORY`
  only when the page allocator fails. Pinned user memory (0x71) has no budget either.
- **nvdriver:** one ceiling for everything `rmapi_node.c` holds, allocations, their page arrays and DMA maps, the
  retained pools and pinned user pages together: 7/8 of `totalram_pages()` (`nv_rs_rmapi_total_max_pages`). With
  `runtime_engines=1` (the default) the driver's own pages may take all of it (`nv_rs_rmapi_memory_max_pages`); with
  `runtime_engines=0`, 256 MiB per live GPU. Past it the allocation is `NV_ERR_NO_MEMORY` (0x51) before a page is
  allocated. The page allocation itself uses stock's flags.
  - Before this entry the driver's pages had a ceiling of their own, half of RAM. A 32 GiB host then refused the 18 GiB
    host-visible buffer of `dEQP-VK.ssbo.unsized_array_length.float_offset_explicit_size_64b_length64_2` (and `_varptr`):
    `NV_ESC_RM_VID_HEAP_CONTROL` `ALLOC_SIZE`, flags `0x400d`, attr `0x4a000000` (LOCATION PCI, NONCONTIGUOUS,
    WRITE_COMBINE), 0x51 five times, and the CTS reported NotSupported. Stock 620.85.02 grants it on the same host.
- **Why:** an allocation of all free memory with `__GFP_RETRY_MAYFAIL` reclaims the host's page cache and swaps its
  programs out before it fails; the ceiling keeps an eighth of RAM for the host. It was there before this entry; only
  the half-of-RAM split for the driver's own pages is gone.
- **Stock's likely reason:** the page allocator is the budget, and `__GFP_RETRY_MAYFAIL` keeps the OOM killer out.
- **Suspect it when:** a system-memory (or host-visible Vulkan) allocation of more than 7/8 of RAM, or one that with the
  driver's other pages and pinned user memory passes 7/8 of RAM, fails with 0x51 where stock allocates it; Vulkan reports
  `VK_ERROR_OUT_OF_DEVICE_MEMORY`, the CTS NotSupported "Out of memory" for a buffer of 4 GiB or more.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_total_max_pages`, `nv_rs_rmapi_memory_max_pages`, comments
  `stock divergence SD-162`), `src/nvidia/src/rmapi/alloc_registry.rs` (`AllocLedger::can_admit`, which applies them),
  `tests/offline/test_rmapi_sysmem_budget.py`.
- **Status:** open, to stay.

### SD-4542: larger GPU pages of system memory need whole runs and a 4 KiB kernel
- **Stock:** 580.178.04 `nv_alloc_pages` (`kernel-open/nvidia/nv.c:3865-3877`) takes the order from the GPU page size
  on every kernel page size and returns `NV_ERR_INVALID_ARGUMENT` for a page size of zero. `nv_alloc_system_pages`
  (`nv-vm.c:494-549`) rounds the request up to whole chunks (`NV_CEIL`) and hands out only the first `num_pages` of
  them, so the last chunk may be short.
- **nvdriver:** `nv_rs_rmapi_os_alloc_pages` gives a GPU page above the kernel's page only on a 4 KiB kernel, up to
  2 MiB, and only for a `count` that is a whole number of runs. A short last run, a larger GPU page on a 16 KiB or
  64 KiB kernel, a page size that is zero, below the kernel's or no power of two are `NOT_SUPPORTED` (0x56).
- **Why:** `count` reaches this function in 4 KiB pages, and the DMA map and the user mapping of the record index it
  in kernel pages. On a larger kernel page the two would describe different bytes. The class `0x3e` constructor
  rounds the size up to the GPU page (`memory.rs`, `resources_for_arch`), so its requests are whole runs.
- **Stock's likely reason:** a guess: its OS layer converts between RM pages and OS pages (`os.c`), so one path serves
  every kernel page size and any length.
- **Suspect it when:** a system-memory allocation with BIG or HUGE pages fails with 0x56 on an arm64 kernel with
  16 KiB or 64 KiB pages where stock grants it, or a caller other than the `0x3e` constructor asks for a length that
  is not a multiple of its GPU page.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_os_alloc_pages`, comment `stock divergence SD-4542`),
  `tests/offline/test_rmapi_wb_ho_pool.py` (`sc8c`).
- **Status:** open.

## System memory release

### SD-70: the L2 eviction at system-memory release on Maxwell, Pascal and Volta
- **Stock:** `_memdescFreeInternal` (`src/nvidia/src/kernel/gpu/mem_mgr/mem_desc.c`) evicts a GPU-cached system-memory
  descriptor through `kmemsysCacheOp_GM200` on the owning GPU, waiting on GPU timeouts (`GPU_TIMEOUT_DEFAULT`, 4 s on
  bare-metal graphics GPUs, `ga10x_gsp.rs`), and frees the pages whatever the status. The waits are time-based:
  `_nv041575rm` (KernelMemorySystem HAL +0x120, GM107-GV100) starts one timeout for the cache operation and passes it
  to every register poll (`_nv041588rm`, polling through `_nv059505rm`); the sysmembar flush it sends first has its own
  (`_nv018613rm`).
- **nvdriver:** (1) each of the three registers (`0x70000`, `0x70010`, `0x70004`) gets its own limit of 10,000 reads
  instead of the time limit, so the limit is time under the RM API node lock, not a deadline; all three are
  always attempted, so a release whose eviction fails spends up to 30,000 BAR0 reads (when all three registers stay busy). The pages are freed
  after a timeout, as in stock, and the failure is logged. (2) With no live engine (GPU retired by
  `deactivate_runtime`) nothing is evicted and nothing is logged.
- **Why:** (1) the existing bus-flush poll is reused. (2) there is no register lease.
- **Suspect it when:** dmesg shows `sysmem release: GPU L2 eviction failed`; freeing many objects on a sick GPU is slow.
- **Code:** `src/nvidia/kernel/rmapi_engine.rs` (`evict_sysmem_from_l2`, `uflush_checked_pci`),
  `src/nvidia/src/rmapi/memory.rs` (`release`, through the engine the caller holds). The same eviction runs before UVM
  maps cached system memory (`rmapi_node.rs`) and for the control of SD-247.

### SD-247: `FB_FLUSH_GPU_CACHE` on Maxwell, Pascal and Volta evicts all system-memory lines, and nothing else

- **Stock:** `0x2080130e` takes an aperture, write back and/or invalidate, the full cache or up to 500 addresses, and an
  FB flush (`ctrl2080fb.h`, public source). For system memory `kmemsysCacheOp_GM200` (public source) writes `0x70000`,
  then `0x70010`, then for an invalidate `0x70004`; for peer memory it uses `0x70008`; for video memory the open sources
  hand the request to the physical RM. An undefined request "will result in an error" (`ctrl2080fb.h`).
- **nvdriver:** each request for system memory, and each FB flush, runs the one eviction of SD-70: all system-memory lines
  are written back and invalidated, also for a list of addresses or a write back alone. Requests for video and peer memory
  still answer OK and do nothing. The time limit is that of SD-70.
- **Why:** the eviction exists and does at least what is asked. The registers for video memory are not established, and an
  error there would be new for callers that get OK today.
- **Stock's likely reason:** a smaller operation costs less.
- **Suspect it when:** a program that flushes often is slower than on stock, or data in video or peer memory is old after
  a flush.
- **Code:** `src/nvidia/src/rmapi/ctrl_ext7.rs` (`flush_gpu_cache_evicts_sysmem`, comment `stock divergence SD-247`),
  `src/nvidia/src/rmapi/gpu.rs` (`CMD_SUBDEV_130E`).
- **Status:** open.

### SD-203: the pool of single pages has no shrinker, and `HEAP_RECLAIMABLE` leaves it out

- **Stock:** 620.73.04 keeps freed system memory in one pool per page size, by default 4 KiB, 64 KiB and 2 MiB
  (`NV_ENABLE_SYSTEM_MEMORY_POOLS_DEFAULT`, `nv-reg.h:1013`). Each has a shrinker (`nv-vm.c:709-723`), and `FB_GET_INFO`
  index `0x44` is the memory in all of them (`nv_get_reclaimable_memory_usage`, `nv-vm.c:1150`). 580.178.04 has neither
  the pools nor the index.
- **nvdriver:** the pools of larger chunks (`nv_rs_pat_pool`, `nv_rs_wb_ho_pool`) have a shrinker, the order-0 pool
  (`system_memory_pool_retain_mb`) has none. `0x44` counts the first two. By default the order-0 pool is not used.
- **Why:** the index says how much memory the kernel can take back, and it cannot take back the order-0 pool.
- **Stock's likely reason:** all its pools can shrink, so it needs no distinction.
- **Suspect it when:** `system_memory_pool_retain_mb` is not 0, and `0x44` is lower than the memory the driver holds; or
  the host runs short of memory while that pool is full.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_reclaimable_pool_pages`, comment `stock divergence SD-203`).
- **Status:** open.

## InfoROM

### SD-97: the `RI` InfoROM locator and mount can refuse some states that stock may accept
- **Stock:** 580.178.04 `_nv037083rm` finds the InfoROM of GM107 to GV100 through an `RI` record in the VBIOS. A `0xbad`
  read of `NV_PMC_BOOT_1` is only logged. When bits 17:16 of that register are 1, `_nv031028rm` reads a VF register
  (`0x8f020` or `0xf020`) to decide if this path is open. `_nv051772rm` masks the `0xe208` word for the image offset and
  does not check it for a fault. `_nv000059rm` sets up the SPI path for DCB version 0x40 or higher, and reads the
  version from stock's own copy of the VBIOS. What it does with a DCB pointer that is absent or too low is not
  established. `_nv037083rm` answers `NOT_SUPPORTED` (0x56) and mounts nothing when `inforom+0x670` is clear or the Spi
  object (`+0x200`) gives no device. `_nv037150rm` sets the flag and `_nv051519rm` constructs the device at adapter
  bring-up; an allocation or a construction can fail there. `_nv051772rm` refuses while a reset-in-progress flag is set
  (`gpu+0x917`, `+0x918`, `+0x926`). The PROM reads toggle bit 0 of `0xe208`.
- **nvdriver:** on Maxwell the locator reads expansion-image headers without image checksums; on Pascal it retains the
  checksum and repeated-read validation described below. Both refuse when `NV_PMC_BOOT_1` is a PRI-fault or all-ones
  word, and when its bits 17:16 are 1
  (the VF register is not read). It refuses a PRI-fault or all-ones `0xe208` word with status 0x40, the status of an
  unaligned offset. The DCB check gives no version when the word with the DCB pointer or the word with the version is a
  PRI-fault or all-ones word, or when the pointer is below 0x40. The mount applies all these checks. It also refuses a
  VBIOS image that does not start at PROM offset 0 (an image with an NVGI prefix), before it
  looks for the `RI` record. It reads the PROM window without an SPI object, so the flag and the device count as present
  (`Gates { spi_flag: true, spi_device: true }`) and their allocation or construction can't fail. The reset flags have
  no counterpart, and `0xe208` is only read. After a refusal the three InfoROM controls answer as on a board without an
  `RI` record.
- **Why:** these words are the only input for each decision, and the reader takes them from the card and not from a
  checked copy. A fault word can look like an aligned offset or a valid version. Where stock's answer is not known or
  needs a register that is not modelled, "no InfoROM" is the safe answer. Only the zero-based view has evidence (a Tesla
  P40 dump and the trace of #1454): the offsets are not translated for another base, and stock's answer for such an
  image is not established. This driver has no SPI object and does no
  such reset.
- **Stock's likely reason:** guess: a card that returns fault words this early fails elsewhere in stock's bring-up, so
  this path does not check again. Also a guess: stock shares one SPI device object with the firmware update path, which
  also writes.
- **Suspect it when:** nvdriver reports no InfoROM on a Maxwell or Pascal board where stock reports one, most of all when
  bits 17:16 of `NV_PMC_BOOT_1` are 1 or the VBIOS image has an NVGI prefix; or stock reports none and nvdriver reports
  one.
- **Code:** `src/nvidia/src/gpu/inforom_locate.rs` (`boot1_admits_vbios_path`, `admits_mount`, `flash_offset_on_card`),
  `src/nvidia/src/gpu/rom_dcb.rs` (`inforom_version`), `src/nvidia/kernel/rmapi_inforom.rs` (`mount_ri_block_fs`).
- **Status:** open.

### SD-104: the InfoROM flash file system is found by its magic, and a damaged image version reads as absent
- **Stock:** `_nv037083rm` takes the area's flash offset and size from an `RI` record in the VBIOS and clears bit 0 of
  `0xe208` around its reads. `_nv037086rm` (`0x20800156`) turns only a missing `IMG` object (0x57) into `NOT_SUPPORTED`
  and returns the reader's status for a damaged one (0x25, or 0x1f when it is too short). It copies all 16 version bytes.
  `_nv037095rm` (`0x2080014b`) reads the whole object unless it is already loaded, and returns the same statuses: 0x25
  for a failed block checksum or a missing first block, 0x1f when a later block is missing. When two current blocks
  hold the same part of an object, `_nv013795rm` checks the header fields and checksum of both. It keeps the good one,
  or the one with the higher sequence byte; if neither is good, nothing is mounted and all queries say `NOT_SUPPORTED`.
  It compares only for an object whose first current block has state bit 2 set (`7708f4`). For the others (`IMG`,
  `OBD`, `OEM`, `ROM` on the boards seen) the first of the two in flash is read, good or not. The same goes for current
  blocks at different offsets that overlap, in every object: `_nv013754rm` (`76ec48` to `76ec64`) takes the first one
  in flash that covers the wanted byte, whatever the sequence bytes say, and a bad checksum there is the answer 0x25.
- **nvdriver:** on the Tesla P100 PCIe 16 GB and GV100, and for `PBL` on every Pascal board (SD-128), it scans the
  PROM window for the `JFFS` block and writes no register. A missing and a damaged `IMG` both answer `NOT_SUPPORTED`,
  and so does an empty version string; the 16th version byte is always 0. The bytes of `0x2080013f` past `board699PartNumber`, which stock leaves alone, are zeroed.
  It compares two current blocks for the same part in every object, whatever state bit 2 says. Of overlapping blocks at
  different offsets, `PBL` takes the good one with the higher sequence byte at each point where the block before it
  ended; `IMG` and `OBD` take the one whose offset had its first good block later in flash. A newer block for the same
  offset replaces that block, but keeps its place in this order.
  Maxwell and Pascal locate the area through the VBIOS `RI` ISBN record and mount that exact JFFS area. On Maxwell,
  an enabled lookup with an `RI` record reads the `ECC` object from that located area. A complete walk with no `RI`
  skips the old flat PROM and JFFS-window searches. With `ri_inforom=0`, when the walk is refused, or when the
  located-area mount fails, the old search runs. `0x2080014b` answers `NOT_SUPPORTED` until an activation has read
  this file system.
  `0x2080014b` takes the version from the object's first block alone: it answers when only a later block is damaged or
  missing, and answers `OBJECT_NOT_FOUND` when the first one is. Of two current blocks for the same part it checks that
  header bytes 9 to 15 are zero and the checksum (waived by state bit 3), but not every header field that stock checks.
  It compares sequence bytes modulo 256, and skips both when neither is good.
  `0x20803404` (repair status) answers `NOT_SUPPORTED` without an InfoROM read; with a mounted Maxwell InfoROM it
  answers OK and two zero bytes, matching stock 580.178.04 executed offline with the Quadro K2200 VBIOS.
  `0x20801322` on GV100 reports the list in force (SD-111), or why the last activation read none. Stock
  (`_nv037253rm`) also keeps a list that it loaded, but after a failed read every call tries again, unless the object
  was found missing. Without an activation the
  answer is 0x56: with `runtime_engines=0` a device node opens all the same, where stock starts the GPU or fails the
  open. It is 0x56 too when the page allocator refuses the list, which fails the activation; stock's control asks only
  the InfoROM. For a list whose size word is too small, nvdriver answers 0x25 also when the flash lacks the rest of
  the list (stock: the reader's status, which can be 0x1f) or the size is below 8 and the version unknown (stock:
  0x56). With a known version it answers 0x56, and stock 0x25, for a size word from 1,537 to 32,768 when the flash
  holds that much, and for one from 1,426 to 1,536 when the last block reaches past byte 1,536. Above 32,768 both
  answer 0x56. A list with pages in a flat `ROM` directory is used first; stock reads none.
  Every other GPU without GSP-RM answers `0x20801322` as GV100 does, except that a virtual GPU without a list answers
  OK with 0 pages. For a Maxwell board an activation does not read the list from this file system (SD-128 names the
  boards where it does), so it answers 0x56, also where stock finds a list.
- **Why:** the scan needs no VBIOS walk and no register write, and the existing P100 answers stay as they are. The
  retired pages are read when the page allocator needs them, into a buffer larger than any known list (1,292 bytes).
  The rules for two copies and for overlapping blocks were written with the scan, not taken from stock. No flash image
  seen has either, so nothing has needed stock's rules yet.
- **Stock's likely reason:** guess: the record is authoritative when the flash holds more than one image. For the
  objects without a comparison: stock's own code makes no second copy of them. Its update refuses them (`_nv013803rm`,
  `770dbf`, 0x56). Its sweep takes only sectors without a block of state bit 2 clear (`76eef0`, `770bdd`) and moves only
  blocks with that bit set (`76f29f`, `770c04`). The update goes by object and the sweep by block; no object seen mixes
  current blocks with and without the bit.
- **Suspect it when:** `nvidia-smi -q` shows no serial number or image version, or N/A for "OEM Object" or "ECC
  Object", on a board where stock shows them, shows
  another image's data, or shows N/A for the image version or a version for an object where stock reports an error, or
  the retired pages of a GV100 stay unknown until the next activation after one failed read, or with
  `runtime_engines=0`, or the retired pages differ from stock's on a flash where two current `PBL` blocks overlap
  (likewise image version and board data with two current `IMG` or `OBD` blocks), or the retired pages of a Maxwell or
  Pascal board are N/A where stock shows a number.
- **Code:** `src/nvidia/src/gpu/gp100_inforom.rs` (`find_area`, `newer`, `pick_chunks_in_range`, `collect_versions`,
  `pick_chunk_covering`, `read_pbl_into`),
  `src/nvidia/kernel/rmapi_node.rs` (`apply_live_inforom_retired_pages`),
  `src/nvidia/src/rmapi/nvml_ctrl.rs` (`gp100_inforom_image_version`, `gp100_oem_board_info`),
  `src/nvidia/src/rmapi/gpu.rs` (`CMD_ECC_GET_REPAIR_STATUS`).
- **Status:** open.

### SD-5111: JFFS InfoROM areas verified to omit `PBL` confirm PBL absence even with populated `gp100_inforom`

- **Stock:** unverified in stock `580.178.04` internal RM code; observed on bare-metal Quadro P4000 (`10de:1bb1`, `580.178.04`) that a board with a valid JFFS InfoROM omitting `PBL` operates with zero retired pages.
- **nvdriver:** `apply_live_inforom_retired_pages` keeps the `!scratch.info.valid && facts.gp100_inforom.is_none()` guards on the no-partition branch (`#3753`), and keeps `!scratch.info.valid` on the JFFS branch (`5f28528f`), skipping only `facts.gp100_inforom.is_none()` when `block_fs_confirmed_no_pbl` confirms `BlockFsPblRead::AbsentInArea`.
- **Why:** two separate reads run: activation populates `facts.gp100_inforom` (`src/nvidia/kernel/rmapi_inforom.rs:295-341`), while the JFFS PBL audit (`src/nvidia/src/gpu/gp100_inforom.rs:825-857`) only returns a `BlockFsPblRead` classification proving zero current `PBL` blocks, no overlapping current `ROM` copies, and an intact `ROM` directory of supported size `0x40` (10 entries) or `0x70` (19 entries) omitting `PBL`, plus matching post-scan `NV_PMC_BOOT_0`. Applying the no-partition `gp100_inforom.is_none()` guard there would reject valid non-ECC JFFS boards.
- **Stock's likely reason:** Guess: stock checks the parsed InfoROM `PBL` object presence directly instead of gating on whether another activation read populated an InfoROM snapshot.
- **Suspect it when:** a GP104/GP10x board with a clean JFFS InfoROM unexpectedly skips VRAM carving (audit failed closed), or carves without retired pages on a board that actually carries retired pages in a `PBL` object.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`apply_live_inforom_retired_pages`, comment `stock divergence SD-5111`), `src/nvidia/kernel/rmapi_inforom.rs`, `src/nvidia/src/gpu/gp100_inforom.rs` (`jffs_area_confirmed_without_pbl`).
- **Status:** open.

### SD-4959: Maxwell's `RI` locator skips the image checksums that stock reads
- **Stock:** `_nv060125rm` builds the VBIOS image list and checksums each image except code type 3 and images with
  NPDE flag bit 2 set. `_nv037083rm` walks that list, skips a `BV` record, and takes the first `RI` record.
- **nvdriver:** Maxwell walks the image headers and ISBN records without reading image payloads for checksums. It
  validates the extents of the images and their metadata, and walks the whole chain again before confirming absence.
  The located JFFS area header and each current 128-byte block are checked instead. Pascal retains its full-image
  checksum and stability checks. A later image with no `55 AA` prefix is still accepted when its PCIR/NPDS signature
  is valid; the walk validates that signature rather than requiring the prefix on every image. An image whose checksum
  stock rejects is still used here.
- **Why:** Maxwell avoids slow whole-image checksum reads; JFFS validation still checks its area header and blocks.
- **Stock's likely reason:** guess: one function builds the image list for every reader of the VBIOS, and the checksum
  protects all of them from a damaged flash.
- **Suspect it when:** nvdriver mounts a Maxwell VBIOS whose image checksum stock rejects, or a malformed chain is
  treated as confirmed absence.
- **Code:** `src/nvidia/src/gpu/rom_prom.rs` (`descriptors_into_headers`),
  `src/nvidia/kernel/rmapi_inforom.rs` (`locate_ri_inforom`).
- **Status:** open.

### SD-111: the first list of retired pages that has any stays in force until the GPU is removed
- **Stock:** reads the list again at the first open after a last close, when it builds a new heap (`_nv044120rm`,
  `_nv043851rm`). In persistence mode a last close keeps both. A system resume only unloads and loads the GPU
  (`_nv000817rm`), so the heap and its list stay. There is no PCIe error handler (`nv-pci.c`), and no start while a file
  is open (`nv.c`).
- **nvdriver:** the runtime keeps running after the last close, so only an activation reads the list: at the first open,
  at a resume, and at the open after a PCIe error. The last two can find clients that still hold memory. The first list
  with pages then stays, whether a later read fails, finds no pages or finds others. Each page has one address for ECC
  on and one for ECC off. Which of the two is kept back is chosen when the list is applied, and stays with it even if a
  later activation reads another ECC state. A list without pages stays against a failed read, but a later list with
  pages replaces it, also after a resume, where stock keeps its empty one: this only takes more pages out of use.
  `0x20801322` always describes the list in force. A GPU that is added again after a removal starts without a list. All
  Pascal boards and older GPUs use the same code.
- **Why:** dropping a page from the list lets the allocator hand out memory that is known to be bad.
- **Stock's likely reason:** guess: its list lives as long as the heap that was built from it.
- **Suspect it when:** a page added to the flash while the GPU is bound is still used, or missing from
  `nvidia-smi -q -d PAGE_RETIREMENT`, after all files were closed, or old pages are listed after the flash changed. Or
  a retired page is handed out, or the wrong one kept back, after a later activation read the ECC state differently.
- **Code:** `src/nvidia/kernel/rmapi_node.rs` (`apply_live_inforom_retired_pages`, `nv_rs_rmapi_gpu_add`).
- **Status:** open.

### SD-237: on GV100, Pascal, and Maxwell, an unread ECC mode on first activation excludes both retired-page addresses of each PBL entry

- **Stock:** 580.178.04 `_nv043894rm` (`0x4e9e87..0x4e9f8c`) queries `0x20801322` (`0x4e9f18`, `_nv057676rm`
  `0x474628..0x47463f` returning the two 28-bit PFNs) and tests the single boolean ECC state byte (`0x4e9f7a`; on
  GV100 derived from `_nv041619rm` / FECS `0x409660` bits 16/15 in `_nv031834rm` `0x6782ab..0x6782cb`, per SD-113).
  For each returned row it selects one address for reservation (`+0 << 12` at `0x4e9f50` when nonzero, `+8 << 12` at
  `0x4e9f81` when zero; `_nv043851rm` `0x4d07b7` -> `_nv035539rm` `0x72de20` handles allocation failure, per SD-125).
  There is no unknown-mode branch and no fallback to `0x9a050c` bit 0 (SD-113).
  A page that stock itself retires on a board with HBM gets the same address in both places (`_nv045624rm`
  `0x492ac4..0x492b21`, stored by `_nv037297rm` `0x774c32..0x774c54`), so such an entry adds no extra page here.
- **nvdriver:** on GV100 and Pascal (flat PROM `ROM` directory or `JFFS` flash file system, `has_flash_page_list`,
  SD-128) and on Maxwell, where the InfoROM ECC input follows SD-104 (located-area `ECC` object when found, no
  search after confirmed absence, legacy search when disabled, refused, or mount fails), `refresh_ecc_enabled` reads
  `GpuFacts::ecc_control_register()` (`0x9a0470` on GP102 per `_nv044321rm`, `0x9a050c` on other chips),
  retrying once if the first read fails or returns a PRI-fault word. If no valid
  reading has been seen yet (`GpuFacts::known_ecc_enabled() == None`),
  activation still succeeds and `apply_live_inforom_retired_pages` excludes the deduplicated union of both the ECC-on
  and ECC-off PFNs of every PBL entry (up to 128 distinct 4 KiB pages for a 64-entry PBL in `rmapi::memory::Table` and
  in the GV100 downward runtime allocator `mmu::vram::RetiredPages`; the top 48 MiB, UVM, and legacy/Pascal runtime
  window exceptions of SD-125 still apply). `0x20801322` keeps reporting the original PBL records, and per SD-111 the
  first nonempty list stays in force until the GPU is removed.
- **Why:** guessing ECC off when `0x9a050c` cannot be read on first activation leaves ECC-on retired pages allocatable
  for the whole binding, risking repeated uncorrectable memory errors, whereas failing activation over a transient mode
  read would refuse to open the card.
- **Stock's likely reason:** guess: stock reads ECC state once during chip initialization before building the heap and
  assumes that boolean is known when reserving PBL pages.
- **Suspect it when:** up to twice as many 4 KiB pages (at most 512 KiB) are held out of the VRAM heap and runtime
  window after a first activation whose `0x9a050c` reads failed.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`ecc_enabled_known`, `known_ecc_enabled`), `src/nvidia/src/rmapi/memory.rs`
  (`set_retired_pfn_lists`), `src/nvidia/src/mmu/vram.rs` (`RETIRED_PAGES_MAX`, `RetiredPages`),
  `src/nvidia/kernel/rmapi_node.rs` (`refresh_ecc_enabled_with`, `apply_live_inforom_retired_pages`), comment
  `stock divergence SD-237`. **Status:** open.

### SD-128: a GeForce with a list of retired pages would keep them out of use
- **Stock:** `_nv043894rm` asks for the list when it builds the heap only on a Tesla and on some Quadro boards
  (`_nv030208rm`, GPU slot `0x3b8`). The query `0x20801322` has no such test, and no test of the chip (`_nv037253rm`).
- **nvdriver:** the page allocator gets the list of every Pascal board and of GV100. It keeps back what the query reports.
- **Why:** a page that the board marks as bad is not good on a GeForce. No GeForce image seen has a list, so today
  nothing changes there.
- **Stock's likely reason:** guess: page retirement is a feature of the products with ECC memory.
- **Suspect it when:** a GeForce, or a Quadro that stock leaves out, has a little less free memory than with stock and
  `0x20801322` lists pages.
- **Code:** `has_flash_page_list` in `src/nvidia/src/rmapi/gpu.rs`, `activate_legacy_runtime` in
  `src/nvidia/kernel/rmapi_node.rs`.
- **Status:** open.

## RM control translation

### SD-3535: the engine partner list is answered for the graphics engine of a GV100 only

- **Stock:** 580.178.04 `0x20800147`, run offline for GV100, lists for any engine the other engines on its runlist that
  share the PBDMA of the runqueue (`kfifoGetEnginePartnerList_GM107`): `OK` also for copy engines, video engines and
  SEC2, `0x57` for an engine that is not there.
- **nvdriver:** answers graphics engine 0 of a GV100 with the classes `0xc36f`, `0xa06c` and `0x9067`. All other queries
  and chips are refused as before. It also refuses if the device-info table can't be read or has another shape, or if
  either of the two copy engines has no PCE.
- **Why:** the graphics engine is the case that this change covers.
- **Stock's likely reason:** one rule for every engine.
- **Suspect it when:** a program gets `0x56` or `0x1f` from `0x20800147` where stock returns a list.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`stock divergence SD-3535`).
- **Status:** open.

### SD-280 — Native RM reports an empty encoder list but does not enumerate live sessions

- **Stock:** 580.178.04 `_nv057827rm` writes zero at `0x5c9c2f` when session reporting is disabled. With session reporting enabled, `0x5c9c50`–`0x5c9cae` returns the actual count for a null pointer or an empty list. The control ignores the count input in those two cases, but a user's call reaches it only with a list that the parameter copy accepts: `_nv026822rm` (`0x9a7a1`) and `_nv054260rm` (`0xa4e50`) return `INVALID_ARGUMENT` if only one of the count and the pointer is zero, or if the list is longer than 1 MiB (32,768 records). With a non-null pointer and active `A0BC` sessions, `_nv016121rm` (`0x5c9aa8`–`0x5c9b8f`) requires capacity 512 and returns the session records; a different capacity returns `INVALID_ARGUMENT`.
- **nvdriver:** Native `0x2080016e` writes zero to the count if that GPU has no live `A0BC` objects, whatever count and pointer the caller passes. The check of a user's list before that is the one of stock. With a live object it returns `NOT_SUPPORTED` for both count-only queries and requests for records.
- **Why:** Native RM does not implement the session record list. A count of zero would give applications the wrong result on a GPU with a live encoder session.
- **Stock's likely reason:** Guess: a count-only query lets applications check occupancy without allocating a record buffer.
- **Suspect it when:** NVML can query idle encoder sessions, then reports `Not Supported` while an encoder session is active on the same GPU.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`stock divergence SD-280`).
- **Status:** open.

### SD-133: the revision in the GPU part number comes from `PMC_BOOT_0`, not `PMC_BOOT_42`
- **Stock:** `_nv030823rm` takes the major and minor revision from `PMC_BOOT_42` (`0xa00`, bits 19:16 and 15:12) when
  the adapter is initialised. `0x208001a4` (`_nv030456rm`) returns them.
- **nvdriver:** without GSP-RM it takes them from `PMC_BOOT_0` bits 7:4 and 3:0, which it already has.
- **Why:** no second register read is needed. Both registers have the same revision in every register trace that has
  them: GK208B B1 (`0xb060b0b1`, `0x106b100b`), GM107 A2, GP102 A1 and GV100 A1. Other chips were not compared.
- **Stock's likely reason:** guess: `PMC_BOOT_42` is where it takes the whole chip id from.
- **Suspect it when:** the last part of the GPU part number in `nvidia-smi -q` differs from stock.
- **Code:** `part_revision` in `src/nvidia/src/rmapi/gpu.rs`.
- **Status:** open.

### SD-122: the L2 layout query `0x20801328` is refused before activation, and is 0 for a partition that does not exist
- **Stock:** `_nv057670rm` reads the registers during the query and always answers OK. On Pascal and Volta it gives LTC
  mask 0 from the chip's largest partition count on (GPU slot `0x420`: 8 on GP100 and GV100, 6 on GP102 and GP104; not
  established for GP106 to GP108). Below that count, and on GM20x for every number, it uses the fuse word
  `0x21d70 + 4 * partition`, also when the board has no such partition.
- **nvdriver:** reads the registers once, at activation. Before that, or when a read fails or gives no answer, GM20x,
  Pascal and Volta get NOT_SUPPORTED. From the board's own partition count (`0x22438`) on, both masks are 0.
  `0x20801346` uses the same layout: it is refused in the same cases, and its types 2, 3 and 5 have the same masks.
  Its type 4 alone gets NOT_SUPPORTED when a read of an FBPA register (`0x2243c`, `0x22458`, `0x21c14`) fails,
  gives no answer, or shows no FBPA.
- **Why:** the control has no register access, and the fuse word of a partition that does not exist is no layout.
- **Stock's likely reason:** guess: its clients ask only for the partitions that exist.
- **Suspect it when:** a client gets NOT_SUPPORTED from `0x20801328` on a GPU that is not activated, or a trace shows an
  LTC mask of stock for a partition above the count.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`CMD_FB_1328`), `src/nvidia/src/rmapi/l2_layout.rs` (`L2Layout::partition`),
  comments `stock divergence SD-122`.
- **Status:** open.

### SD-123: `0x20801346` refuses some query types that stock answers
- **Stock:** `_nv057664rm` answers types `0xd` and `0x11` from memory state at MemorySystem `+0x8d2c` to `+0x8d38`. Type
  `0xe` gets status 0 and the error code `0x56` as its mask (slot `0xe40`, `_nv044905rm`). On GV100 stock also computes
  types `0xa` and `0xc`; on older chips it gives them the status `0x40`, as we do.
- **nvdriver:** gives these queries the status NOT_SUPPORTED (`0x56`), as for an unknown type. The other queries of the
  same call are answered.
- **Why:** the memory state is not known, no stock run shows its values, and an error code is not a mask.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a profiler on Maxwell, Pascal or Volta reports no memory subpartition or slice counters.
- **Code:** `src/nvidia/src/rmapi/l2_layout.rs` (`fs_info`, comment `stock divergence SD-123`).
- **Status:** open.

### SD-138: the GPU PDI is refused when its fuse words were not read
- **Stock:** `0x20800102` reads the two words of index `0x23` and `0x24` from the fuse block at each call
  (`_nv029324rm`) and returns them unchecked. It answers `NOT_SUPPORTED` only on a chip without these words (Maxwell).
- **nvdriver:** the activation of a Pascal or GV100 board reads the words. Before it, with `runtime_engines=0`, or when
  a word is a PRI error or `0xffffffff`, the answer is `NOT_SUPPORTED`, as on Maxwell.
- **Why:** the PDI names one board, so an error word or another number must not take its place.
- **Stock's likely reason:** guess: the fuse block can always be read once the GPU has started.
- **Suspect it when:** `nvidia-smi -q` shows N/A for "GPU PDI" on a Pascal or GV100 board.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`gpu_info_v2_for_gpu`, `gp100_pdi_from_fuses`),
  `src/nvidia/kernel/rmapi_node.rs` (`refresh_live_pdi_from_fuses`).
- **Status:** open.

### SD-100: the 595/610 clock and power replies are rebuilt from the 580 ones
- **Stock:** its own driver answers `0x2080_9019` (12,336 B), `0x2080_a0a7` (17,676 B), `0x2080_a613`
  (79,936 B), `0x2080_90b0` (1,056 B) and `0x2080_a0a8` (23,180 B) in the caller's layout (recorded from 595.112.07 on a Quadro RTX 6000).
- **nvdriver:** asks 580 GSP-RM and copies each record to its place at the wider stride. Only the part of a record
  (and of the `0x2080_a613` tail) seen populated in both layouts is copied: bytes past it are left zero and the
  reply is still `OK`. In `0x2080_a613`, if channel 9 is empty, `+0x1558` holds the board total from the header.
- **Why:** the layouts are not in the open headers, and only one card's replies are recorded.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** `nvidia-smi` of 595 or 610 shows N/A or an error for power, energy or clocks on a card
  other than a TU102, or a different board power than 580 on the same card. A field missing on another card is
  the first thing to suspect: check the 580 reply for non-zero bytes past the copied part.
- **Code:** `src/nvidia/src/rmapi/r620_translate.rs` (`widen_records`, `decode_single_reply`).

- **Status:** open.

### SD-3315: a 620 caller's clock-domain control records lose the bytes 620 added at `+0x3c`

- **Stock:** 620.85.02 answers `0x2080_901b` (clock-domain GET_CONTROL) and takes `0x2080_d01c` (SET_CONTROL) at
  2,108 B from its own GSP-RM: the 580 `0x3c`-byte header and 32 domain records `0x40` B apart instead of `0x3c`.
  Each record keeps the 580 fields and adds 4 bytes at `+0x3c`. One of 620 GSP-RM's per-domain exporters fills
  `+0x3c`/`+0x3d` from its object (`gsp_ga10x.bin` RM task image VA `0x10c6d90`, importer `0x10c7202`); the other
  writes nothing past `+0x3b` (`0x10c6bd0`). 620 `libnvidia-api.so.1` reads and writes the two bytes only for
  records of type `0x10` (`0x33525`, `0x33857`).
- **nvdriver:** on 580 GSP-RM it sends the header and the first `0x3c` bytes of each record at the 1,980-byte 580
  size and moves the answer back. A GET answers the 4 bytes as zero; a SET with any of them non-zero is refused
  with `NOT_SUPPORTED` rather than half applied. On a GV100 both controls refuse with `INVALID_STATE` at either
  size, as at 580.
- **Why:** 580 GSP-RM has no field for them; its per-domain exporters stop at `+0x3b` (VA `0x1101dc0`,
  `0x1102500`).
- **Stock's likely reason:** not applicable.
- **Suspect it when:** on a chip whose clock domains include type `0x10` (not the GA10x: a stock RTX 3090 reports
  types `0x0b` and `0x03` in `0x2080_9019`), a 620 tool reads a different value at record `+0x3c`/`+0x3d` from
  stock, or a SET that gives them a value fails with `NOT_SUPPORTED`.
- **Code:** `src/nvidia/src/rmapi/r620_translate.rs` (`CMD_CLK_DOMAINS_GET_CONTROL`, `clk_domains_control_copy`,
  `decode_single_reply`).
- **Status:** open.

### SD-165: without GSP-RM, `0x800294` follows the Tesla fuse alone, and an unreadable fuse word gives no brand

- **Stock:** 580.178.04 `_nv030821rm` leaves a board with the Tesla fuse (`0x21510` bit 0) without the Quadro and NVS
  bits only if bit 1 of OBJVBIOS+0x534 is also set (`_nv037435rm`: BIT `'i'` data byte 0x25). Without that bit it goes on
  as for a Quadro. The boards of `_nv038618rm` (most Tesla V100, the Tesla M10) skip this step. A word that could not be
  read is used as it is. `_nv022200rm` also clears both bits for a virtual workstation licence (`_nv030593rm` = 3) and
  when `_nv030607rm` is true (meaning not established).
  `gpuFlags` bit 4 of `0x202` and `0x205` (`_nv031410rm`) is set for the same Quadro bit, unless the board is an NVS;
  the licence state and `_nv030607rm` do not clear it.
- **nvdriver:** the fuse alone decides, with the same list of boards. A word that could not be read gives no brand: an
  unreadable `0x214f8` gives neither NVS nor Quadro, `0x22400` no Quadro, `0x21ed4` no Titan, and `0x21510` neither NVS
  nor Quadro on a board that is not in the list. There is no licence state.
- **Why:** the attach reads registers, not the VBIOS. The bit is set in the VBIOS files of the Tesla P4, P40, P100 and
  V100 that we have (8 files), and clear in the 693 other files of Maxwell, Pascal and GV100 that have the byte. An
  unreadable word says nothing about the board.
- **Stock's likely reason:** guess: a board with the fuse can also be sold with a VBIOS for workstations.
- **Suspect it when:** a program that asks for the brand itself gets 0 where stock gives 1, on a Tesla that is not in the
  list and whose VBIOS does not have the bit. A Tesla M4, M6, M40 or M60 is perhaps such a board: we have no VBIOS of
  them. `nvidia-smi` shows `Tesla` on both.
- **Code:** `src/nvidia/src/rmapi/brand_caps.rs` (`from_attach`), comment `stock divergence SD-165`; `gpuFlags` bit 4 in
  `rmapi/system.rs` (`GpuTable::attached`); `GR_GET_INFO` `MAXCLIPS` in `src/nvidia/src/rmapi/gpu.rs` (`GpuFacts::gr_max_clips`).
- **Status:** open.

### SD-136: the clock event reasons and the power capping time come from nvdriver's own clock governor
- **Stock:** `0x2080a081` (`_nv058499rm`) asks a policy object of `Perf` (`+0x881b0`). The reply has the active reasons
  at `+0x4c` and times in ns. Which limit sets a reason, and when, was not established. A recording of a Tesla P100
  with no compute job has bit 0 (SW Power Cap) set; one of a Tesla V100 up to 206 W has no reason. On a GV100 the CPU
  driver makes the times, not the PMU (`_nv015023rm`: the stored sum, plus now while it runs). `_nv015037rm` starts
  the time of a policy for reference point k when the limit of the policy is below that point, and stops it when it
  is not. The reference time at `+0x10` is PTIMER (`_nv059579rm`), and the sums are 0 after GPU init. Policy 0
  (power) follows the perf limits `0xb3`/`0xb4` (`_nv015035rm`); its time for point 2, the VBIOS rated TDP clock
  (vpstate `0x11`, `VPSTATE` header byte `+6`), is at `+0x68`. The times from `+0x1c + 8 * k` are the total time below
  reference point k from any cause (`_nv050860rm`), not a time for each reason.
- **nvdriver:** on GV100 bit 0 is set while `PowerCapGovernor` holds the GPC clock below its target, from the first
  power reading above the limit until the cap is at the target again. After a thermal step it is also set while the
  power is at most 10 W below the limit, because the cap does not rise then. Without a power sensor it is set while the
  limit is low enough to lower the clock. In a tick whose reading failed after there was one, and in one that skips its
  read after that, it is set while the cap of that tick is below the target and below the cap of the thermal tier. From
  such a tick whose estimate lowers the cap, it stays until the cap is at the target again. If the power has lowered the
  cap (a reading above the limit, or the estimate) and the cap is equal to that of the thermal tier, bits 0 and 1 are
  both set, and that interval adds no time. It is also set without a reading for the input limits (SD-186). Bit 1 (SW
  Thermal Slowdown) is set while the thermal tier (75 C, 81 C) is the lower cap. An idle GPU has no reason. Of the
  times, only `+0x68` counts, from 0 at the start of the runtime worker. It counts the time between two ticks of the
  worker (5 Hz) if at the first only the power held the clock, from a power reading, with a cap below the rated clock,
  and at the second the clock was still not above that cap. So the reason can be active while the time does not move.
  The number misses some of the time for which the power holds the clock below the rated clock: a thermal step, a
  missing reading and an idle GPU add nothing (stock's time is inferred to run on at idle while the limit stays set),
  one interval adds at most 1 s, and the interval that is open when the worker stops is lost. With no rated clock in the
  VBIOS nothing counts. The sum moves in steps and `+0x10` does not, so a rate over a short window can pass 100 %.
  `+0x10` is PTIMER, or 0 if it cannot be read. The times from `+0x1c` stay 0. While waiting at idle (SD-186), there is
  no reason and `+0x68` pauses (stock Tesla at 0% / P0 / 1290 MHz showed none; Quadro showed Idle ~2 s post-load; PMU
  lifts at idle though `_nv015037rm` has no idle check; nvdriver never shows Idle; missing reads restore bit 0 in
  Active, LowPower gives 0). Other chips without GSP-RM have no governor and show no reason.
- **Why:** the reasons must name what lowers the clock, and in nvdriver that is this governor, not a PMU policy.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** `nvidia-smi -q -d PERFORMANCE` shows other clock event reasons than stock under the same load, or
  `nvidia-smi dmon -s v` shows 0 for thermal violations while that reason is active, or the SW Power Capping time
  differs from stock's under the same load.
- **Code:** `src/nvidia/src/gpu/thermal_power.rs` (`PowerCapGovernor::clock_reasons`, `count_capped_ns`),
  `src/nvidia/kernel/pmu_bringup.rs` (runtime tick), `src/nvidia/src/rmapi/nvml_ctrl.rs` (`perf_clocks_throttle_reasons_counters`).
- **Status:** open.

### SD-179: a GPC or TPC fuse word that cannot be read gives no answer
- **Stock:** `_nv018499rm` and `_nv018518rm` make the GPC and TPC masks from the fuse words `0x21c1c` and
  `0x21c38 + 4 * GPC` without a check of the value. With `0xbadf1100` in `0x21c38` the GPC gets all its TPCs, and with
  all ones it gets none (GV100, run offline).
- **nvdriver:** `GrFloorsweeping::from_read` refuses a used word that is all ones or `0xbadxxxxx`. The graphics
  information controls then answer `NOT_SUPPORTED` or an older good value, and the next open of the device node reads
  the words again.
- **Why:** such a word says nothing about the GPU, and a program cannot tell a wrong TPC count from a right one.
- **Stock's likely reason:** guess: its register read reports the error, and a lost GPU stops other calls soon.
- **Suspect it when:** `nvidia-smi -q` or CUDA has no GPC, TPC or core count on a Maxwell, Pascal or Volta GPU that
  works in other respects.
- **Code:** `GrFloorsweeping::from_read` in `src/nvidia/src/rmapi/gpu.rs`.
- **Status:** open.

### SD-147: Maxwell answers a temperature limit only without the sensor offset

- **Stock:** 580.178.04 `_nv016237rm` (controls `0x20808540` and `0x20808546`) adds or takes off a sensor offset (thermal object
  `+0x7044` or `+0x7320`) when byte `0x8` (add the offset) and byte `0x14` (the temperature has the offset) of the
  request ask for it. On Maxwell the first value comes from the VBIOS thermal table or from `_nv059296rm`. A GTX 750 Ti
  has 9 C: executed offline, event 6 gives 96 C without the offset and 105 C with it.
  Stock keeps a copy of the enable word `0x20798` from the start of the GPU (`_nv059382rm`), but reads the register of
  the event for each request (`_nv059340rm`, `_nv059330rm`). It answers event 9 with the low byte of `0x20724` minus
  64 C when that event is enabled and a PMU flag (`+0x99f`) is 0 (`_nv059384rm`). For an enabled event 0, 1 or 2 it
  answers `OK` with the temperature `0x7fffffff`. Both were executed offline with the bits set by hand; with the
  registers of a GTX 750 Ti stock refuses these four events.
- **nvdriver:** answers only a request with both bytes 0, and `NOT_SUPPORTED` for the others. An event register with 0 C
  is also `NOT_SUPPORTED`; stock answers 0. Events 0, 1, 2 and 9 are always `NOT_SUPPORTED`. The enable word and the
  registers of events 3 to 8 are read once, each time the GPU is activated, and not for each request.
- **Why:** nvdriver does not read this offset. Without it, the answer would be a wrong limit. 0 C is an event register
  that nothing has set. NVML asks only for events 3 to 8. A request does not have to read the GPU.
- **Stock's likely reason:** guess: the limits of some sensors are for the hottest place of the chip, and a client can
  ask for the limit at the sensor or at that place.
- **Suspect it when:** a client other than `nvidia-smi` finds no slowdown or shutdown limit on Maxwell, or a trace shows
  `0x20808540` or `0x20808546` with byte `0x8` or byte `0x14` set, or with event 0, 1, 2 or 9. Also when a limit does not change after
  something wrote `0x2070c` to `0x20720` on a running GPU.
- **Code:** `src/nvidia/src/rmapi/maxwell_therm.rs` (`event_temperature`, `MaxwellThermalLimits`), comment
  `stock divergence SD-147`; read in `activate_legacy_runtime` in `src/nvidia/kernel/rmapi_node.rs`.
- **Status:** open, until the offset is read from the VBIOS. No client is known that needs the other differences.

### SD-167: the VBIOS load record `0x2080880a` is all zeros on Maxwell, Pascal and Volta

- **Stock:** 580.178.04 `_nv057392rm` (flags `0x48`, 624 bytes) copies `OBJVBIOS+0xfdc..+0x124c` and returns `OK`, or
  `NOT_SUPPORTED` when the GPU has no OBJVBIOS (`GPU+0x20c8` is NULL). The VBIOS constructor `_nv059933rm` fills that
  block while it loads the image: byte 0 is the source it used (3 supplied, 4 cache, 6 ACPI, 7 PROM; 2, 8 and 9 for the
  registry, legacy `0xc0000` and callback paths), then eight 0x58-byte records, one for each source, whose first byte is
  0x34 until that source is tried and then 0 or an error code; the record of an image check also lists the images it
  walked. The last record starts at `+0x1248`, the descriptor-parse diagnostic. On a GPU run by GSP-RM the control is
  `ROUTE_TO_PHYSICAL`, so GSP-RM answers it from its own OBJVBIOS (580 `gsp_ga10x.bin` task VA `0x1445054`, copy from
  `+0xf5c`; 620 `0x134ca34`, from `+0xfc4`), or refuses it with `NOT_SUPPORTED`.
- **nvdriver:** a GPU keeps the block in `GpuFacts::vbios_load_record`, taken from a finished `rom_acquire` run with
  `LoadRecord::capture`, and the control copies it. The activation of a Maxwell, Pascal or Volta GPU does not run
  `rom_acquire`: it reads the VBIOS facts from the PROM, then from ACPI `_ROM`, and keeps no record. The control then
  answers `OK` with 624 zero bytes, as before. A GSP GPU sends the control to GSP-RM, and GSP-RM's `NOT_SUPPORTED` is
  the answer (`gsp_not_supported_is_final`).
- **Why:** nvdriver's own read does not follow stock's source sequence: it has no image cache, does not check the image
  with `_nv059839rm`, and reads single words instead of the whole image. A record built from it would describe checks
  that were never made.
- **Stock's likely reason:** a diagnosis of why a board's VBIOS came from a given source (for example ACPI after a bad
  PROM checksum).
- **Suspect it when:** a tool on a pre-GSP GPU reads `0x2080880a` and reports source 0 or every source as succeeded.
  Only `libnvidia-api.so.1` of the 580.178.04 userspace has the command number.
- **Code:** `src/nvidia/src/rmapi/ctrl_ext.rs` (`CMD_BIOS_GET_TABLE_880A`, comment `stock divergence SD-167`),
  `src/nvidia/src/rmapi/gpu.rs` (`GpuFacts::vbios_load_record`), `src/nvidia/src/gpu/rom_acquire.rs` (`LoadRecord`).
- **Status:** open, until the pre-GSP activation loads the VBIOS through `rom_acquire` and keeps its `LoadRecord`.

### SD-124: a kernel caller cannot send an engine or class list above 1 MiB
- **Stock:** `embeddedParamCopyIn` (580.178.04, `embedded_param_copy.c`) returns first for a kernel caller, so the
  lists of `0x00800201`, `0x20800123` and `0x20800124` have no size limit there. A user caller gets `INVALID_ARGUMENT`.
- **nvdriver:** `INVALID_ARGUMENT` for a kernel caller too. On Turing and later `0x20800123` also still refuses a
  count without a list and a list without a count from a kernel caller, because the GSP-RM route answers it before
  the server and does not know the caller.
- **Why:** the plan of the list copy does not know the caller. A plan for a longer list would give a user with a bad
  pointer a copy fault in place of `INVALID_ARGUMENT`.
- **Stock's likely reason:** not applicable: it trusts kernel callers.
- **Suspect it when:** a kernel client gets status `0x1f` from one of these controls.
- **Code:** `src/nvidia/src/rmapi/server.rs` (`control_with_version`), `src/nvidia/src/rmapi/node.rs`
  (`nested_plan`), `src/nvidia/kernel/gsp_route.rs` (`pre`, `gpu_get_engines_v1_gsp`),
  `src/nvidia/src/rmapi/abi.rs` (`control_list_refused`).
- **Status:** open.

### SD-245: a kernel caller gets an answer to the display INTERNAL controls `0x20800a01`, `0x20800a4b`, `0x20800af0`
- **Stock:** the three controls (DISPLAY_GET_STATIC_INFO, 36 bytes in 580.178.04 and 32 in 620.85.02;
  DISPLAY_GET_IP_VERSION, 4 bytes; DISPLAY_ACPI_SUBSYSTEM_ACTIVATED, none) have flags 0xc0, ROUTE_TO_PHYSICAL |
  INTERNAL (`g_subdevice_nvoc.c` in both releases). `serverControl_ValidateCookie` (`control.c`; `_nv056312rm` +0x65
  in the closed 580 `nv-kernel.o`) returns `NOT_SUPPORTED` for an INTERNAL control unless the request comes from RM
  itself (`bInternal`). That holds for user callers and for kernel modules: `nvidia-modeset` goes through
  `Nv04ControlKernel`, which uses `RMAPI_EXTERNAL`. Only RM's own calls get an answer: CPU-RM's `kern_disp.c` and
  `disp_common_ctrl_acpi.c` (behind `0x00730117`) send them to GSP-RM on Turing and later. On Maxwell to Volta the
  physical handlers run in the same module (`_nv057596rm`, `_nv057595rm`, `_nv057993rm`): `NOT_SUPPORTED` without a
  display object (`gpu+0x1f70`), else the static information from the display HAL (`disp+0x16a8`), the IP version
  from the GPU's HAL (`gpu+0x6e0`), or `OK` after the display's ACPI pass (`_nv024892rm`). With a display object
  `0x20800a4b` always returns `OK`, and the value depends on the chip (HAL index 0x18 GM107 to 0x23 GV100):
  - GM108 (0x19): 0, without a register read (`_nv031098rm`).
  - All others: `_nv031099rm`, or `_nv031100rm` through `disp+0x1170` on GV100, reach `_nv024198rm` / `_nv024200rm`.
    These ask the fuse object (`gpu+0x1e78`, `+0x150`, `_nv028946rm`) for display fuse 0xff00003b. If the query
    succeeds and the display is fused off, the value is 0xffffffff. Otherwise it is display register `0x610018`,
    read through the display's own register interface.
- **nvdriver:** user callers get stock's answer (`ControlMethod::caller_check`, `gsp_route::validate`). nvdriver's
  in-kernel callers (stock `nvidia-modeset.ko` through the bridge, the integrated UVM) pass the INTERNAL check. Without
  GSP-RM they get the headless answer (`NOT_SUPPORTED`, nothing written) on every chip, also on a board with display
  outputs. With GSP-RM the control goes to GSP-RM, which runs its own physical handler (that answer is not known
  offline; on a GA102 with display outputs it should be the display's).
- **Why:** nvdriver's own kernel code stands where RM's own calls stand and needs INTERNAL controls on the GSP-RM route.
  The physical handlers of a pre-GSP display are not modelled: they need the display unit's capability registers and
  the display object of the closed driver, and nothing in nvdriver calls them. For `0x20800a4b` nvdriver has the fuse
  (`DisplayFuse`), but no read of `0x610018`; that read needs a check on a pre-GSP board with a display first.
- **Stock's likely reason:** INTERNAL controls are the protocol between CPU-RM and the physical RM, not an API.
- **Suspect it when:** a kernel module gets `OK` (Turing and later) where stock gives `0x56`. No client of the stock
  driver sends these controls: `nvidia-modeset` does not name them, and the command numbers are not in the code of the
  580.178.04 userspace libraries and tools (one unaligned match in the read-only data of `libnvidia-present`).
- **Code:** `src/nvidia/src/rmapi/ctrl_ext.rs` (`CMD_INTERNAL_DISP_0A01`, `dispatch`), comments
  `stock divergence SD-245`; the kernel-caller pass is `ControlMethod::caller_check` (`control_access.rs`) and
  `gsp_route::validate`.
- **Status:** open.

### SD-246: a kernel caller gets an answer to the INTERNAL control `0x20800a45`, and a fixed one on Maxwell
- **Stock:** NV2080_CTRL_CMD_INTERNAL_PERF_PFM_REQ_HNDLR_DEPENDENCY_CHECK (no parameters) has flags 0xc0,
  ROUTE_TO_PHYSICAL | INTERNAL (`g_subdevice_nvoc.c`, 580.178.04 and 620.85.02). Every caller outside RM, kernel
  modules included, gets `INVALID_ARGUMENT` for parameters (`_rmapiRmControl`), else `NOT_SUPPORTED`
  (`serverControl_ValidateCookie`; `_nv056312rm` +0x65 in the closed 580 `nv-kernel.o`). Its one caller is RM's own
  platform request handler (`platform_request_handler.c`, when the ACPI GPS `_DSM` is there), which sends it to GSP-RM
  on Turing and later. On Maxwell to Volta the physical handler `_nv058104rm` runs in the same module:
  `INVALID_STATE` without the Perf object (`gpu+0x2068`), the Pmgr object (`gpu+0x22e8`), Perf's Virtual P-state
  container (`perf+0x1ff8`) or `pmgr+0x2d8`; `NOT_SUPPORTED` when the container is empty (byte 0 clear or u16
  `+0x1a == 0xffff`); else `OK`. Both objects exist on every one of these chips: `pmgr+0x2d8` is a 0x188-byte child
  that Pmgr's construct method `_nv051507rm` creates without a condition (`_nv015172rm`, `_nv006707rm`), and
  `_nv051069rm` allocates the container before it looks for a table (`_nv051079rm` on Maxwell, `perf+0x357` set;
  `_nv051081rm` on Pascal and GV100). So a working GPU never gets `INVALID_STATE`. On Pascal and GV100 the container
  has an entry when the VBIOS Virtual P-state table is version `0x20` or `0x21` with a row whose P-state byte is in
  `1..=0x0f` (`_nv000271rm`, `_nv013055rm`, `_nv013054rm`).
- **nvdriver:** user callers get stock's answer (`ControlMethod::caller_check`, `gsp_route::validate`). nvdriver's
  in-kernel callers pass the INTERNAL check. On Pascal and GV100 they get the physical handler's answer, `OK` or
  `NOT_SUPPORTED`, from the VBIOS table (`GpuFacts::vbios_has_vpstates`). On Maxwell, and when the table could not be
  read, they get `INVALID_STATE`. With GSP-RM the control goes to GSP-RM.
- **Why:** nvdriver's own kernel code stands where RM's own calls stand. Maxwell's `_nv051079rm` reads table 1.0 only
  when bit 7 of byte 6 of the P-state table is set (`_nv000278rm`) and Perf counts more than one clock domain
  (`perf+0x1bb8`, `_nv050980rm`); that count comes from clock objects that are not modelled. Two conditions of the
  Pascal and GV100 path are not checked either: the P-state group must hold 1 to 10 P-states, and `gpu+0x2120` must
  not select the other builder of the container (byte `+0x7cc`, `_nv061010rm`). Nothing in nvdriver sends the control.
- **Stock's likely reason:** INTERNAL controls are the protocol between CPU-RM and the physical RM, not an API.
- **Suspect it when:** a kernel module gets `0x40` (Maxwell), `OK` (Pascal, GV100) or a GSP-RM answer (Turing and
  later) where stock gives `0x56`. No client of the stock driver sends this control (`nvidia-modeset` does not name it, and the command
  number is not in the 580.178.04 userspace libraries and tools).
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`read_prom_has_vpstates`), `src/nvidia/src/rmapi/gpu.rs`
  (`GpuFacts::vbios_has_vpstates`), `src/nvidia/src/rmapi/ctrl_ext.rs` (`CMD_INTERNAL_PERF_CHECK_1FF8`, `dispatch`),
  comments `stock divergence SD-246`; the kernel-caller pass is `ControlMethod::caller_check` (`control_access.rs`) and
  `gsp_route::validate`.
- **Status:** open for Maxwell and for the kernel-caller pass.

### SD-127: R620 userspace on 580 GSP-RM is told the 620 ZBC depth table size, not the firmware's own
- **Stock:** 620.85.02 CPU-RM forwards `NV9096_CTRL_CMD_GET_ZBC_CLEAR_TABLE_SIZE` (`0x9096_0106`, ROUTE_TO_PHYSICAL)
  to 620 GSP-RM, whose handler answers DEPTH from a per-chip size HAL (3 on every variant that is not the 0 stub, so `(1, 2)`) and an
  unknown table type with `(0, 0)` (`gsp_ga10x.bin` 620.85.02, ZbcApi export table). A GA102 capture shows
  `(1, 2)`. 580 GSP-RM answers `(1, 15)` for DEPTH and for any type other than COLOR.
- **nvdriver:** with `ga10x_gsp=1` (580 firmware) and a file that negotiated R620 or later, the 580 answer is
  rewritten to the 620 one. The 580 firmware's depth table itself still has 15 entries, so a depth clear value
  that lands at index 3 or above (a `SET_ZBC_DEPTH_CLEAR` with a new value; whether 620 firmware refuses that
  third value is not established) is in the table but not in the range R620 userspace reads.
- **Why:** 620 userspace walks every entry of the reported range with `0x9096_0107`; the 580 range cost 13 extra
  controls per table walk (156 in one Vulkan CTS case) and differed from stock.
- **Stock's likely reason:** not applicable (the 620 firmware has the smaller table).
- **Suspect it when:** a Vulkan/GL depth fast clear with a non-default depth value behaves differently from stock
  under 620 userspace on the 580 firmware, or `0x9096_0102` succeeds where stock refuses it.
- **Code:** `src/nvidia/src/rmapi/r620_translate.rs` (`zbc_table_size_reply_r620`),
  `src/nvidia/kernel/gsp_route.rs` (`r620_reply_on_580`).
- **Status:** open.

### SD-191: under the 580 interface, a refused control whose size changed with R620 is held to the caller's release only when that is 580 or 620+
- **Stock:** each release checks the parameter size against its own export table before anything else
  (`_rmapiRmControl`, INVALID_ARGUMENT `0x1f`), and only then refuses a caller outside RM an INTERNAL control
  (`serverControl_ValidateCookie`, NOT_SUPPORTED `0x56`) or a kernel-only one (`rmControlValidateClientPrivilegeAccess`,
  INSUFFICIENT_PERMISSIONS `0x1b`). Measured on an RTX 3090 (GA10x GSP route, user process): stock 620.85.02 answers
  `0x20800a01` (`NV2080_CTRL_CMD_INTERNAL_DISPLAY_GET_STATIC_INFO`, 36 bytes in 580.178.04, 32 in 620 without
  `bFbRemapperEnabled`) with `0x56` for 32 bytes and `0x1f` for 36.
- **nvdriver:** with no driver profile (580.178.04 tables) the 31 such controls of
  `server::r620_refused_resized_control` take the size of the issuing file's release (`Node::negotiated_major_for`:
  the file's own negotiation, else that of the control file it is registered to with `NV_ESC_REGISTER_FD`, else the
  driver's version): 620 or later its 620.85.02 size, 580 or earlier the 580 size,
  each then refused as stock. A file of a release between them (595, 610) has both sizes accepted, since neither is
  known to be its own. `0x20800ac6` is left out (4,104 bytes in 580.178.04 and 620.73.04, 4,112 in 620.85.02), so a
  620.85.02 file sending 4,112 bytes gets `0x1f` where stock gives `0x56`. A kernel caller keeps the 580 size. Under a
  driver profile the profile's own table decides, as stock.
  `0x20804003` (694,280 bytes in 580, 695,432 in 620) is above the copy bound of the adapter (`node::MAX_PARAMS`,
  256 KiB): stock copies its block in (`serverControlApiCopyIn` before `serverControl_ValidateCookie`, with
  `bUnlockedParamCopy`; limit 32 MiB for a method that is not NON_PRIVILEGED, 620.85.02 `control.c:255-258`,
  `param_copy.c:83-99`, `rs_server.c:1514-1519`), nvdriver refuses it unread (`Server::control_refusal`; a forwarded
  GSP-RM device or subdevice as the resource it is mirrored to, `Node::host_target_mirror`), so a block that stock
  would fail to copy (a bad pointer) gets the refusal here instead of stock's copy fault.
- **Why:** the 580 tables cannot know the caller's release, and these controls are refused whatever the size, so
  holding the size to the release costs nothing and nothing is forwarded or translated.
- **Stock's likely reason:** not applicable (one release, one table).
- **Suspect it when:** a 595 or 610 program gets `0x56` or `0x1b` where its own driver gives `0x1f` (or the reverse)
  from one of these controls on the 580 interface, or a 620.85.02 program gets `0x1f` from `0x20800ac6`, or a
  program that sends `0x20804003` with an unreadable pointer gets `0x56` where stock gives a copy fault.
- **Code:** `src/nvidia/src/rmapi/server.rs` (`r620_refused_resized_control`, `refused_control_size`,
  `control_size_accepted`, `control_refusal`), `src/nvidia/src/rmapi/node.rs` (`control_plan_for_file`,
  `prepare_with_file_owner`, `host_target_mirror`),
  `src/nvidia/kernel/gsp_route.rs` (`validate`); comments `stock divergence SD-191`. Completeness:
  `tools/oracle_rm_controls_620.py --check`, `server_tests::r620_refused_resized_controls_match_the_profiles`.
- **Status:** open.

### SD-248: a UGPU GID request of R620 userspace on a Blackwell or Rubin GPU on 580 GSP-RM gets the GPU's GID
- **Stock:** 620.85.02 CPU-RM answers `NV2080_CTRL_CMD_GPU_GET_GID_INFO` (`0x2080014a`) by `flags` MODE
  (`subdevice_ctrl_gpu_kernel.c:3727-3738`): UGPU (1) calls `gpuGetUgidInfo` (`gpu.c:5458-5513`), whose
  `gpuGenUgidData_HAL` is `gpuGenUgidData_GB100` on GB100..GR102 (`g_gpu_nvoc.c:1558-1568`) and the NOT_SUPPORTED stub
  on every older chip. 580.178.04 does not read MODE and always returns the GPU's GID.
- **nvdriver:** on the 580 firmware (`ga10x_gsp=1`), a caller served R620 or later gets 620's MODE check before 580
  GSP-RM is asked (`r620_translate::gid_info_r620_status`): INVALID_PARAMETER for MODE 2..7, INVALID_FLAGS for a
  UGPU request whose TYPE is not SHA1, NOT_SUPPORTED for a UGPU request below Blackwell. A SHA1 UGPU request on a
  Blackwell or Rubin GPU still goes to 580 GSP-RM, which answers with the GPU's GID. A caller of a release between
  580 and 620 (595, 610, 615) keeps the 580 answer for every MODE.
- **Why:** the UGID is made by `gpuGenUgidData_GB100`, which was not read, from data 580 GSP-RM does not give the
  kernel side. The 620 MODE check for the other releases was not established.
- **Stock's likely reason:** not applicable (one release, one handler).
- **Suspect it when:** R620 userspace on a Blackwell GPU booted on 580 GSP-RM shows a UGPU UUID (`UGC-` prefix
  under stock) equal to the GPU's `GPU-` UUID.
- **Code:** `src/nvidia/src/rmapi/r620_translate.rs` (`gid_info_r620_status`), `src/nvidia/kernel/gsp_route.rs`
  (`gid_info_r620_on_580`).
- **Status:** open.

### SD-146: `vaRangeLo` of `0x801806` after a device's default space was set is GSP-RM's
- **Stock:** CPU-RM answers `NV0080_CTRL_CMD_DMA_ADV_SCHED_GET_VA_CAPS` itself (no ROUTE_TO_PHYSICAL;
  `deviceCtrlCmdDmaAdvSchedGetVaCaps_IMPL`, `dma.c:603`). With `hVASpace` 0 it describes the GPU group's global
  space, or the device's own once it has one; the global space and a device-made one start at the 1 MiB reserved
  base (`vaStart` 0), but a default set by `NV0080_CTRL_CMD_DMA_SET_DEFAULT_VASPACE` (`0x801812`, privileged) is a
  0x90f1 object's space and starts at that object's `vaBase`.
- **nvdriver:** on the GSP-RM route `vaRangeLo` for `hVASpace` 0 is 1 MiB, except on a device that has had a
  `0x801812` that may have applied (GSP-RM accepted it, or its outcome was lost after the request was posted) and
  on a duplicate of such a device made afterwards: there GSP-RM's answer stays. GSP-RM starts a space made without
  a base at 64 MiB, so when the default was set from a 0x90f1 made without `vaBase` and without
  `NV_VASPACE_ALLOCATION_FLAGS_ALLOW_ZERO_ADDRESS`, ours says 64 MiB where stock says 1 MiB (with that flag stock
  starts the space at 0, `gpu_vaspace.c:1029`; GSP-RM's answer for that case is not established). A device that shares (`hClientShare`) another client's device whose default was set, and a duplicate
  made before a set through its source (or the source after a set through the duplicate), is answered 1 MiB.
- **Why:** the kernel side does not follow which 0x90f1 a `0x801812` names, share chains, or which mirrors are
  duplicates of one device, on this route.
- **Stock's likely reason:** not applicable (CPU-RM owns these objects).
- **Suspect it when:** a kernel client (UVM) that sets a device default space sees a different `vaRangeLo` than
  under stock, or allocates VA below 64 MiB on stock and not on ours.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`answer_cpu_rm_device_dma`, `mark_default_vaspace_set`,
  `Mirror::default_vaspace_set`, `post_dup_object`).
- **Status:** open.

### SD-132: only the fan policy's thermal channel comes from the ROM

- **Stock:** 580.178.04 sends the group (unit `0x14`, class `0x23`) once per open with every ROM channel. On two
  Quadro GV100 that is 24 rows, mask `0x1f7c3fff`, tag byte 1 (`_nv000263rm` `0x2a4272`); a Tesla V100 ROM holds the
  same 24 rows. `_nv000263rm` parses the rows, `_nv000261rm` applies the adjustment table, `_nv016161rm`
  (`0xa779a7..0xa77a25`) sets the valid range, `_nv058885rm` (`0xa74148..0xa7419c`) and `_nv016153rm`
  (`0xa77b49..0xa77b5c`) write them.
- **nvdriver:** the group has 16 rows, mask `0xffff`, tag byte `0xff`. The row of the channel that the type-1 fan
  policies name is stock's. The other 15 are a startup row: device 0, provider 0, no valid range, 125 C maximum. All
  16 are startup rows if no policy names a channel, two policies name different ones, the channel is above 15 or not
  on device 0, or the VBIOS is not available or not valid.
- **Why:** channel 0 has to exist: the PMU's leakage equation names it (entry byte `+0x1d`, PMU `0x11cc4`, `0x19b6b`)
  and halts if it is missing (`0x19b80`). Most other ROM rows belong to thermal devices that the driver does not send
  yet. Slots 14 and 15, which stock leaves empty, stay filled as before.
- **Leakage input:** with a type-1 fan policy on channel 0, the leakage equation reads stock's row: provider 5, clamped
  to -40..150 C. Without one (Tesla V100) it still reads the startup row, provider 0 without a clamp, where stock reads
  provider 5.
- **Stock's likely reason:** not applicable: it sends all devices first.
- **Suspect it when:** a fan does not follow the GPU temperature, PMU leakage power differs from stock, or it differs
  between a card with a fan policy and one without.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`runtime_pmu_therm_load`), `src/nvidia/src/gpu/gv100_pmu_tables.rs`
  (`gv100_fan_policy_channel_row`), comments `stock divergence SD-132`.
- **Status:** open.

### SD-142: a THERM or FAN group is not written again while an earlier SET of it has no answer

- **Stock:** 580.178.04 has no lock on a group's super-surface area after a timeout. `_nv017944rm` refuses only
  re-entry (`+0xa8`, `0x9423d2`, `0x9424b0`) and clears that flag on every exit (`0x9424a0`). It clears the staging
  copy before each SET (`0x942430..0x942444`) and marks the group as sent only after status 0 (`0x942499`). The send
  goes through `_nv012207rm` to `_nv052461rm` (`0x941d5d`). A timeout parks the sequence in phase 3 (`_nv028625rm`
  `0x5726f2`). The status does not say whether the reply was short or badly framed.
- **nvdriver:** a SET of THERM class `0x22` or `0x23`, or FAN class `0x16` or `0x17`, that was posted and got no
  reply keeps its area. `runtime_pmu_therm_load` asks for both THERM areas before it writes anything and otherwise
  returns `0x63`. Only a late reply with a good checksum and the expected message number frees the area, or the end
  of the PMU session. A damaged late reply is consumed, so no clean one can follow it: the area stays held, and so do
  the command's queue element, its memory and its sequence number. After 14 more low-priority commands that queue is
  full and each later one returns `0x65`. Before, such a reply gave the slot back; the voltage rail SET works this way
  since SD-36. A reply counts as accepted only by the SD-28 rule. The voltage load still goes on after an unclean OK
  reply, but log stage 11 is then missing.
- **Why:** the PMU may read the area at any time until it answers, so a second write could give it a mixed table.
- **Stock's likely reason:** guess, for the THERM groups only: it sends each once per open, so a second write does not
  happen. The FAN groups are written twice without a lock, at open and at close, each time by another group object
  (`_nv027043rm` `0x4631ee`, `0x46324a`; `_nv027079rm` `0x467ec0`, `0x467f1d`).
- **Suspect it when:** a voltage load returns `(0x63, 0x08000063)` or `(0xc0, 0x080000c0)` after a THERM timeout, or
  a fan SET returns `0x63`, or every low-priority PMU command returns `0x65` after a THERM or FAN timeout.
- **Code:** `src/nvidia/src/gpu/pmu_fbq.rs` (`FixedSurface::of_group_set`, `THERM_AND_FAN_SETS`, `receive`),
  `src/nvidia/kernel/pmu_bringup.rs` (`pmu_exec_unit_grp_rpc`, `runtime_pmu_therm_load`), comments `stock divergence
  SD-142`.
- **Status:** open.

### SD-135: the fan of a GV100 belongs to one PMU session, and no later open knows what that session sent

- **Stock:** 580.178.04 builds its cooler and policy objects once from the ROM (`_nv027043rm`, `_nv027079rm`) and
  makes the closing groups from them, so it needs no ROM image at close. It keeps no record of posted fan commands or
  missing answers. The fan client runs if the PMU is in mode 0 (`_nv052305rm`, PMU+0xd8c) and the setup flag
  `OBJFAN+0x139` is set (`_nv027063rm` `0x45e7fb`, `0x45e804`).
  The close `_nv027074rm` (`0x45dc70`) sends FAN_LOAD(0) and looks only at its status. A failure skips the closing
  SETs (`0x45dcc3`). A failed cooler SET (`0x45df8a`) does not stop the policy SET (`0x45dfea`), and no failure stops
  the unload. A third group (class 0x18, `0x45debe`) needs `OBJPMU+0x91b`, which GV100's `_nv052503rm` does not set.
  After a first open that failed, stock skips the unload pass. Whether its object cleanup still reaches the fan close
  is not known. Its open stops at the first failed SET (`0x45d9a3`), so it sends no policies after refused coolers.
- **nvdriver:** a fan session holds the two register words read at open and whether a fan command was sent. It keeps
  the VBIOS image (1 MiB) in memory until `cleanup`, not only during start-up. `cleanup` forgets the session only if
  the ACR unload confirmed the PMU stop. A board whose ROM tables rule out a fan that we can drive gets no session
  and no register read.
  `teardown_gv100_pmu_fan` sends stock's three commands before the PMU detach if a fan group or FAN_LOAD(1) was sent,
  accepted or not, also after a GPU open that failed later. An unclean reply to FAN_LOAD(0) is a failure (SD-28): no SET
  follows. A closing SET whose area the PMU may still read (SD-142) is not sent, nor is the policy SET if the PMU
  accepted no cooler SET; stock's close has no such check. No failure stops the detach or the PMU stop.
  The record ends with the bring-up in any case. A later open with a region still set only runs the ACR unload (SD-116).
- **A failed FAN_LOAD(0) keeps no memory:** the PMU mappings go by the confirmed stop alone (SD-116). That stop means
  that the engine reset was seen on both edges and that the ACR image, loaded after it, halted (`wait_acr_stop`). The
  firmware that ran the fan loop and read the mappings is gone then, whatever it answered.
- **Not sent:** three THERM commands of stock's unload, which are not part of its fan close. The THERM client sends
  them in its own unload `_nv059143rm` (`0xa68fe0`): function 4 (`_nv016256rm` `0xa67870`), function `0x0a`
  (`_nv016253rm` `0xa67740`) and function 3 (`_nv016358rm` `0xa6a940`). This driver has never sent them.
- **Why:** both groups are staged from the ROM rows each time. A PMU that did not stop may still drive the fan.
  A failed open may leave the PMU fan loop running, and its card must get its fan settings back. What the PMU does
  with policies for coolers that it does not have is not known.
- **Stock's likely reason:** guess: its objects also serve fan queries and settings while the driver runs.
- **Suspect it when:** a GV100 with a fan uses 1 MiB more kernel memory than one without. The fan of a GV100
  keeps its last speed after an unload, and the stage 12 line of the PMU power log has a value other than 0.
- **Code:** `src/nvidia/kernel/pmu_bringup.rs` (`FanSession`, `pmu_fan_group_set`, `teardown_gv100_pmu_fan`,
  `cleanup`), comments `stock divergence SD-135`.
- **Status:** open.

### SD-161: a GA10x GPU's BAR1 availability leaves out the static BAR1 prefix, and RUSD's memory sections follow the escape

- **Stock:** the CPU-RM writes RUSD's `bar1MemoryInfo` in `kbusUpdateRusdStatistics_IMPL` (`kern_bus.c`, 580.178.04
  1221-1285, 620.85.02 1223-1296): `bar1Size` is the BAR1 VA space's length and `bar1AvailSize` what its heap has
  free (`eheapInfoForRange`), both in KiB. It runs at the end of every BAR1 map and unmap, failed ones included
  (`kern_bus_gm107.c` 580.178.04 3208, 3301), and at the end of `kbusStatePostLoad_GM107` (730).
  `memmgrGetBAR1InfoForDevice` answers `FB_GET_INFO` `BAR1_SIZE` (`0x05`), `BAR1_AVAIL_SIZE` (`0x1d`) and
  `BAR1_MAX_CONTIGUOUS_AVAIL_SIZE` (`0x1f`) from the same heap. `pmaMemoryInfo` is written by
  `_memmgrInitRUSDHeapSize` at `memmgrStatePostLoad` (total `pmaGetTotalMemory` less `fbOverrideStartKb`, free the
  same) and then by `_memmgrPmaStatsUpdateCb` on every PMA allocation and free (free frames << 16), the values of
  `HEAP_SIZE` and `HEAP_FREE`. Both use the non-polled sequence protocol (`gpushareddataWriteStart/Finish`). GSP-RM
  writes neither. On an idle 256 MiB BAR1 Turing board stock reports 2688 KiB of BAR1 in use.
- **nvdriver:** on the GA10x GSP-RM route with a dynamic BAR1 window (`plan_gsp_dynamic_bar1`), BAR1 VA
  `[0, static_end)` is a permanent 1:1 map of the bottom of VRAM (106 MiB on a GA102 with a 256 MiB BAR1: GSP-RM's
  reserved heap, the internal pool and an 8 MiB client prefix), which stock does not have. `0x1d`, `0x1f` and RUSD's
  `bar1AvailSize` are the aperture less stock's idle 2688 KiB less what the dynamic window maps (`0x1f` also less
  64 KiB and the window's free space outside its largest block); RUSD's `bar1Size` is the aperture
  (`gpu::bar1_stats`). Before, `0x1d` was the window's free space, so the prefix counted as used. The 2688 KiB is
  stock's Turing value. GA102's own idle value has not been recorded. On a Quadro RTX 6000 (TU102) the
  580.178.04 open kernel module [O] reported 259456 KiB available at idle, 256640 KiB with a CUDA context,
  and 258688 KiB after destroying it. A 64 MiB device allocation in that context left BAR1 availability
  unchanged. R580 Turing now counts live dynamic window reservations and falls back to idle figures only
  without window statistics. Which context mappings use the permanent prefix and whether the same reservations
  persist after context destruction remain unverified. The kernel side writes both RUSD sections:
  `bar1MemoryInfo` at the link and after every dynamic-window map, unmap and retried unmap, as stock does, and
  `pmaMemoryInfo` (from `HEAP_SIZE` and `HEAP_FREE`) at the link with what is already free (stock writes
  free = total first), then at the end of each escape, close or GPU release that changed video memory, and of each
  allocation and free the kernel side makes for itself outside an escape (a modeset scanout buffer, an HMM root),
  instead of inside each allocation and free. A section already published with the same values is not written again.
  A GPU whose static BAR1 covers all client video memory (ReBAR) answers stock's static-BAR1 formula, the aperture's
  free VA plus the static map's size less the video memory in use (`gpu::static_bar1_stats`); its `bar1MemoryInfo` is
  written with `pmaMemoryInfo`. Stock also has mappings outside the static one (the console, buffers of another kind
  in pages below 2 MiB) and counts them; nvdriver maps everything through the static one. On an RTX 4090 with
  615.71.09 they came to less than 1.4 MiB in two recordings and to 4.5 to 5.6 MiB in eight others (from
  `nvidia-smi -q`, which shows whole MiB). A static BAR1 that does not cover the client memory gets no
  `bar1MemoryInfo`: the section keeps timestamp 0, and 620 userspace tries its read 100,000 times before it falls back
  to `FB_GET_INFO`.
- **Why:** 620.85.02's Vulkan budget (`libnvidia-glcore`, the function at `0xac1860`) counts `bar1Size -
  bar1AvailSize` as the BAR1 heap's usage and gives it a budget of the heap size less that usage less a reserve.
  With the prefix counted, usage started at 106 MiB, and after a second device's mappings the budget fell to the
  usage (`dEQP-VK.info.device_memory_budget_multi_instance`). Without the RUSD sections, every budget query cost two
  `FB_GET_INFO` controls and 100,000 reads of an unwritten timestamp.
- **Stock's likely reason:** not applicable (stock has no static prefix, and its heap is the CPU-RM's own PMA).
- **Suspect it when:** a program maps more device-local host-visible memory than the window has room for while
  `BAR1_AVAIL_SIZE` or the Vulkan budget still shows space (the values can claim up to `static_end` - 2688 KiB more
  than the window can map; the map then fails with `NV_ERR_NO_MEMORY`, as a full BAR1 does on stock); nvidia-smi's
  BAR1 use differs from stock on a GA10x GPU by more than those mappings.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`bar1_stats`, `static_bar1_stats`),
  `src/nvidia/src/rmapi/rusd.rs` (`write_section`),
  `src/nvidia/kernel/gsp_route.rs` (`static_bar1`, `bar1_stats`, `rusd_write_bar1`, `rusd_write_pma`,
  `rusd_mem_refresh`), comments `stock divergence SD-161`.

### SD-164: a link of a GV100 whose peer has stopped is reported as down without reading its register

- **Stock:** when a GPU is unloaded, `_nv042086rm` marks the other end of each of its links as disconnected. The next
  `0x20803002` on the other GPU then says that the link is not connected. The link state in the same answer still comes
  from the hardware through `0x20800a93` (`_nv057433rm`).
- **nvdriver:** the link state comes from the facts that were stored when the links were trained. The end of a runtime
  removes the links of that GPU at both ends, so `0x20803002` says not connected, link state INIT and sublinks off.
- **Why:** the answer has no register read of its own, and a link without a peer cannot carry traffic.
- **Stock's likely reason:** guess: the control shows the link hardware as it is, for diagnosis.
- **Suspect it when:** a tool shows a link as inactive here and in another state on stock after one GPU of a pair was
  unbound.
- **Code:** `src/nvidia/src/rmapi/system.rs` (`GpuTable::drop_nvlinks_of`, comment `stock divergence SD-164`).
- **Status:** open.

### SD-166: a power-gating parameter list that stock accepts is NOT_SUPPORTED on Maxwell, Pascal and GV100

- **Stock:** 580.178.04 `nv-kernel.o_binary` (proprietary flavour, monolithic RM). `0x20801706`
  QUERY_POWERGATING_PARAMETER (`_nv058223rm`) and `0x20801707` SET_POWERGATING_PARAMETER (`_nv058225rm`) take a list
  of 12-byte entries (`parameter`, `parameterExtended`, `parameterValue`). `embeddedParamCopyIn` (`_nv026822rm`) copies
  the list in first, before the handle lookup, for a user caller only. A list that passes goes to `_nv043115rm` /
  `_nv043147rm`. Both skip an entry whose engine (`parameterExtended`) is above `0x14` or not in the mask at `+0xe0` of
  the power-gating controller (`Lpwr+0x11c0`, `_nv042890rm`). For the other entries the query reads the controller's
  per-engine state and the PMU (parameters 1, 2, 5..8, `0xe`, `0x13`, `0x15`, `0x21`, `0x22`, `0x26`..`0x2b`,
  `0x200`, `0x202`, `0x303`, `0x304`; another one gives NOT_SUPPORTED). The set (parameters 1, 2, `0xe`, `0x303`,
  `0x304`; another one gives INVALID_ARGUMENT) disallows or allows power gating of the engine (`0xe`,
  `_nv042924rm` / `_nv042925rm`) or changes its thresholds. A set without a controller gives NOT_SUPPORTED, and a
  query without one gives OK with the list unchanged.
- **nvdriver:** gives NOT_SUPPORTED, with the parameters unchanged, to every list that stock's copy and handler
  accept. It refuses a NULL list, a zero count and a list the copy refuses with INVALID_ARGUMENT, as stock does, but
  only after the handle lookup. The copy's 1 MiB limit applies only to userspace callers. A serialized request with
  valid handles and the expected parameter size gets LIB_RM_VERSION_MISMATCH before the list check.
- **Why:** nvdriver has no model of the power-gating controller. Its supported-engine mask starts as `0x1ffff7` in
  `_nv021616rm` and loses bits through Lpwr and PMU state that is not settled
  (`reports/gpu-graphics-zbc-validation.json`). A guessed answer would be worse than a refusal, and a set would change
  power gating on the hardware. The only user found is `libcuda.so.580.178.04` (set, parameter `0xe`, one entry),
  and it sends that only after `0x20801704` succeeds, which stock 580 does not export.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a tool on Maxwell, Pascal or Volta reports that ELPG, MSCG or another power-gating feature
  cannot be queried or changed.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`powergating_parameter_list`, comment `stock divergence SD-166`).
- **Status:** open.

### SD-249: `BIF_GET_DATA` of R620 userspace on 580 GSP-RM is answered by 580 GSP-RM once its size check passes
- **Stock:** 620.85.02 CPU-RM answers `NV2080_CTRL_CMD_BIF_GET_DATA` (`0x20803b01`, flags 0x8, no ROUTE_TO_PHYSICAL)
  itself (`subdeviceCtrlCmdBifGetData_IMPL`, `kernel_bif.c:1758-1801`): a `paramSize` above 32 is INVALID_ARGUMENT,
  then `featureId` CONFIG_REG, ASPM and LTR are read on CPU-RM (`kbifGetConfigRegData_IMPL`, `kbifGetAspmData_IMPL`,
  `kbifGetLtrData_IMPL`, `kernel_bif.c:1813-2021`) and any other feature goes to GSP-RM as
  `NV2080_CTRL_CMD_INTERNAL_BIF_GET_DATA`; `flags` gets the status. 580.178.04 routes the whole control to GSP-RM
  (flags 0x48).
- **nvdriver:** on the 580 firmware (`ga10x_gsp=1`), a caller served R620 or later gets 620's `paramSize` refusal
  without a GSP-RM control (`r620_translate::bif_get_data_r620_status`); a request that passes it is sent to 580
  GSP-RM as `0x20803b01`, as for an R580 caller, and gets 580 GSP-RM's answer.
- **Why:** the three CPU-RM feature readers were not compared with 580 GSP-RM's handler, and 580 GSP-RM has no
  `INTERNAL_BIF_GET_DATA`.
- **Stock's likely reason:** 620 moved the config-space reads to the kernel side, which can read the PCIe config space
  itself.
- **Suspect it when:** R620 userspace on 580 GSP-RM reads a PCIe ASPM, LTR or config register value through
  `0x20803b01` that differs from stock's on the same GPU, or gets a different status for an unknown `featureId`.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`bif_get_data_r620_on_580`).
- **Status:** open.

### SD-194: `MSENC_GET_CAPS_V2` of a Maxwell, Pascal or GV100 GPU is refused while one of its inputs is not read

- **Stock:** `_nv046437rm` builds the 5 capability bytes of each NVENC engine from fuse id `0xff000026` (`0x21610` bit 0
  in `_nv029002rm`..`_nv029006rm`) and from the VBIOS values that `_nv037435rm` stored (BIT `'B'` flags and, on Pascal
  `_nv031120rm` and GV100 `_nv031121rm` via GPU+`0x608`, bits 29 and 31 of register `0x22408`; Maxwell's `_nv031119rm`
  returns 0). `_nv022247rm` returns the first table and NV_OK (or NOT_SUPPORTED on `GM108`/`GP108` with no MSENC engine).
  It also does so with no VBIOS object or no BIT `'B'` version 2 token.
- **nvdriver:** the same bytes, reading the BIT `'B'` flags from the ACPI `_ROM` image when available or from the BAR0
  PROM window (falling back to ACPI `_ROM` if BAR0 faults). Returns NOT_SUPPORTED if a required register or both VBIOS
  sources could not be read (the next open retries PROM), or if the VBIOS has no BIT `'B'` version 2 token.
- **Why:** nvdriver does not answer from an input that it did not read.
- **Stock's likely reason:** Guess: its own VBIOS image is a condition of its start.
- **Suspect it when:** a program on a Maxwell, Pascal or GV100 GPU gets NOT_SUPPORTED from `0x00801b02`.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (comment `stock divergence SD-194`).
- **Status:** open.

### SD-5164: GP104 NVENC `hold_reset` skips PRI-fault `ITFEN` write-back while continuing reset, and `state_unload` drops `loaded` before verified reset

- **Stock:** 580.178.04 `_nv046443rm` / `_nv046446rm` (`msencStateLoad_v01_01` / `msencStateUnload_v01_01`, `OBJMSENC`
  HAL `0x1f`) quiesces Falcon `ITFEN` via a raw read-modify-write without checking for BAR0 PRI fault words, does not
  verify `PMC_ENABLE` bit clearance after reset, and does not keep a separate teardown-in-progress state (`loaded =
  false` with pending `active_reset_bit`) across a failed unload.
- **nvdriver:** `EngineRegisters::hold_reset` reads `FALCON_ITFEN` once, skips writing `ITFEN` if the readback is a
  PRI-fault word (`is_pri_fault_word`) so fault bits are never written back, and continues clearing `FALCON_IRQMCLR`
  and the `PMC_ENABLE` reset bit (verifying the cleared bit). `Gp104NvencEngine::state_unload` clears `loaded = false`
  before calling `hold_reset` while retaining `active_reset_bit` until reset is verified, so a failed teardown refuses
  new `0xc2b7` channel allocations while allowing a subsequent `state_unload` call to retry the reset.
- **Why:** Prevents writing `0xbadXXXXX`/`0xffff_ffff` fault words back into `ITFEN`, ensures an `ITFEN` PRI fault
  cannot block the `PMC_ENABLE` reset path, and guarantees no new `0xc2b7` channels can be admitted while teardown
  reset is incomplete.
- **Stock's likely reason:** Guess: stock relies on centralized GPU teardown and device-removal paths to handle
  unresponsive engine registers and assumes RM channel allocation is already closed before `StateUnload` runs.
- **Suspect it when:** `state_unload` skips an `ITFEN` write during a simulated or live PRI fault on `ITFEN` while
  still clearing `IRQMCLR`/`PMC_ENABLE`, or a failed `state_unload` leaves teardown pending (`active_reset_bit` still
  set until a retry of `state_unload` verifies `PMC_ENABLE` reset) and blocks subsequent `alloc_channel` calls with
  `INVALID_STATE` until a subsequent `state_load` succeeds.
- **Code:** `src/nvidia/src/gpu/gp104_nvenc.rs` (`EngineRegisters::hold_reset`, `Gp104NvencEngine::state_unload`,
  comment `stock divergence SD-5164`).
- **Status:** open.

### SD-152: `0x2080853b` omits unsampled non-die/non-local thermal channels and faulted SW-offset channels
- **Stock:** `_nv058639rm` (`NV2080_CTRL_CMD_THERMAL_CHANNEL_GET_STATUS`) queries each requested channel's backing
  `THERM_DEVICE` provider (including I2C/PMU board sensors, HBM2 memory sensors, and additional GPU providers) and
  propagates provider/offset read errors (such as `_nv058976rm`/`_nv058977rm` `0x56`).
- **nvdriver:** when a decoded VBIOS Thermal Channel Table is active, `sampled_thermal_channel_mask` restricts
  `0x2080853b` to local (`tgt_gpu == 0`) GPU die devices (`dev_type` in `0x01 | 0x03 | 0x10 | 0x12`) with verified
  die providers (`0`, `1`, `9`) whose live BAR0 SW offset register (`0x204a0` for provider `1`, `0x206f8` for
  provider `9`) read cleanly without a PRI fault. Unsampled I2C/HBM2 channels, non-local channels, unsupported
  providers, and channels with a faulted offset register are excluded from the returned `objMask` rather than
  returning an unadjusted or fabricated GPU die temperature.
- **Why:** the legacy RM path currently samples only the local GPU die temperature and BAR0 SW thermal offset
  registers, not I2C/PMU or HBM2 thermal sensors (a GV100, which uses no decoded table, reads its HBM2: SD-230);
  failing closed prevents reporting the GPU die temperature under a board/memory sensor identity or as an unadjusted
  hotspot reading.
- **Stock's likely reason:** stock has live PMU/I2C/HBM2 thermal device drivers for every channel in the VBIOS table.
- **Suspect it when:** `nvidia-smi -q -d TEMPERATURE` reports `N/A` for a board, memory, or secondary thermal
  channel that stock reports on a board with I2C/HBM2 sensors, or omits the hotspot channel after a BAR0 PRI fault.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`sampled_thermal_channel_mask`, `resolve_channel_offset_sw_fxp`).
- **Status:** open.

### SD-5059: PCIe GV100 publishes a worker-cached hotspot and a threshold-matched hwmon alarm

- **Stock:** 580.178.04 routes `0x2080853b` through `_nv058639rm` to the thermal channel status path.
  The VBIOS GPU_MAX channel on PCIe Quadro GV100 and Tesla V100 16 GiB selects thermal device 0,
  provider 6. `_nv059303rm` decodes the signed, calibrated reading at `0x20478`. Stock's
  `_nv059319rm`, `_nv059351rm` and `_nv059325rm` select enabled thermal event levels using
  `0x20798` and `0x20780` and the event mask set by `_nv058847rm`.
- **nvdriver:** the existing worker reads provider 6 once per tick. RM channel 1 takes its signed
  24.8 result from a two-second cache. Hwmon serves the same sample as signed millidegrees Celsius
  in `temp2_input` with label `hotspot`. `temp1_max_alarm` is read-only on the two PCIe profiles.
  A sample requires a fresh activation policy in which event `0x0d` (THERMAL_1, trigger bit 6) is
  the unique minimum behind `temp1_max`. A disabled comparator yields 0. Cold, failed, expired,
  halted or retired cache samples yield `ENODATA` in hwmon. An unavailable hotspot is omitted from
  the RM result mask. The dedicated shutdown threshold and HBM2 have no verified corresponding
  comparator readout, so `temp1_crit_alarm` and `temp3_crit` are absent.
- **Why:** the worker avoids synchronous device access from sysfs and reuses one TSENSE sample for RM.
  It reads only the enable and non-clearing level words for the alarm. Interrupt pending at
  `0x2078c` is outside this sampling path.
- **Stock's likely reason:** the thermal objects support other sensor providers and PMU-managed
  status and event delivery, including consumers of the interrupt acknowledgment path.
- **Suspect it when:** channel 1 is missing immediately after activation or a PMU halt, or
  `temp1_max_alarm` remains unavailable on a board whose minimum slowdown threshold is elsewhere.
- **Code:** `pmu_bringup.rs`, `rmapi_node.rs`, `nvml_ctrl.rs` (`thermal_channel_status_gv100`),
  and `hwmon_adapter.c`. **Status:** open.

### SD-250: R620's `FB_GET_REMAPPED_BANKS` on 580 GSP-RM is NOT_SUPPORTED on every GPU
- **Stock:** 620.85.02 exports `0x20801361` as `NV2080_CTRL_CMD_FB_GET_REMAPPED_BANKS` (8,208 B, flags 0x58:
  NON_PRIVILEGED, ROUTE_TO_PHYSICAL; `g_subdevice_nvoc.c:10622-10635`) and CPU-RM sends it to 620 GSP-RM. Its handler
  (620 `gsp_ga10x.bin` task image VA `0x126f24c`) answers NOT_SUPPORTED when a GPU-level state it checks first is set or
  the GPU object it asks has no instance, and otherwise returns that object's per-chip method, which was not
  resolved. A GA102 answered NOT_SUPPORTED. 580.178.04 has no such control: its `0x20801361` is the 16-byte,
  PRIVILEGED `FB_GET_CPU_COHERENT_RANGE`.
- **nvdriver:** on the 580 firmware (`ga10x_gsp=1`), an 8,208-byte request is answered NOT_SUPPORTED without a GSP-RM
  control (`r620_translate::is_unsupported_r620_control_on_580`); for a caller served R620 or later, whatever its
  privilege (`gsp_route::remapped_banks_r620_on_580`). An R580 caller's request of that size is held to the 580
  control's PRIVILEGED flag first.
- **Why:** 580 GSP-RM cannot answer the 620 control, and its own `0x20801361` is privileged and a different control.
- **Stock's likely reason:** not applicable (the 620 firmware has the control).
- **Suspect it when:** `nvidia-smi -q` of R620 userspace on a Hopper, Ada or Blackwell GPU booted on 580 GSP-RM shows
  no bank remapping information where stock shows some.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`remapped_banks_r620_on_580`), `src/nvidia/src/rmapi/r620_translate.rs`
  (`is_unsupported_r620_control_on_580`).
- **Status:** open.

### SD-218: a GV100 uses its VBIOS thermal policy table only if all required reads succeed
- **Stock:** `_nv058647rm` subtracts the hotspot offset from hotspot thresholds; `_nv059152rm` presets `0xff00` (255 C)
  when absent and refuses 0. `0x2080852a` sets `bPowerPolicy` if stock built the policy named by the power policy header.
- **nvdriver:** the GV100 table counts if its required reads succeeded, it has a policy, and the VBIOS BIT `'i'`
  token is usable (`size <= 0x40` yields unlisted per `_nv037435rm`). Without a newly decoded table, the driver retains
  an earlier table if present; without one `0x2080852a` answers like a Tesla V100 PCIe. Without an offset and on other
  chips, thresholds stay raw. On GV100, `bPowerPolicy` follows 3.x header byte `0x20` (`_nv013040rm`). A refused or
  unsupported Power Policy Table leaves the flag clear and the decoded thermal rows usable. Other chips use TGP limits.
- **Why:** 255 C less is no temperature; conversion was seen on GV100 only. **Stock's likely reason:** Guess: every board with such thresholds has the table.
- **Suspect it when:** `nvidia-smi` shows slowdown/shutdown 15 C high or 83 C max on a Quadro. **Code:** `nvml_ctrl.rs`; `rmapi_node.rs` (`decode_vbios_thermal_policy_for`). **Status:** open.

### SD-206: `PCIE_GEN_INFO` on GM107..GV100 does not apply every input that lowers the configured generation

- **Stock:** `_nv017456rm` (`0x2d`) takes GEN (15:12) from two OBJBIF flags and limits CURR_LEVEL (19:16) to it.
  `_nv017281rm` sets the flags at state load from BAR0 `0x88610`, a FUSE check (`0x21250`) and `0x8c1c0` bits 23:20.
  It can also lower or force them from: a registry override (`OBJBIF+0xa34`, `+0xa38`); host bridge entries (an X79
  without an IvyBridge-E host bridge and one Gigabyte board lose Gen3); and other object flags (`OBJBIF+0x959`,
  `+0x95a`, `OBJGPU+0x91a`, `+0x940`, `+0x94c`, a mobile-type check and a VBIOS device id) whose meanings are not
  established.
- **nvdriver:** reads only the three registers. GEN is also never above the Link Capabilities speed. GPU_GEN is
  taken from the registers only for a Gen3 strap with a clear FUSE bit; otherwise the reply is made from Link
  Capabilities alone. Bit 24 of the reply stays clear.
- **Why:** nvdriver has no copy of stock's host bridge list, registry override or those object flags.
- **Stock's likely reason:** hosts and boards where a link speed is known to fail.
- **Suspect it when:** `nvidia-smi -q` shows a "PCIe Generation / Max" above stock's on the same host, for example on
  an X79 board or a notebook.
- **Code:** `src/nvidia/src/gpu/cpu_rm_info.rs` (`PcieGenRegs`), `src/nvidia/src/rmapi/gpu.rs`
  (`pcie_gen_info_from_caps`).
- **Status:** open.

### SD-283: a bus-info query for data that nvdriver does not have

- **Stock:** 580.178.04 knows the indices 0 to 0x33 of `0x20801823` (`_nv029319rm`, `0x144a50`) and refuses a larger one
  with `0x1f` (`0x144d06`). The older form `0x20801802` returns the status of the newer one (`_nv012976rm`, `0xf3f30`
  to `0xf3f59`). The interrupt number (index 1) is a stored word, given even when it is 0 (`0x144ec0`).
- **nvdriver:** without GSP-RM it has no data for some of these indices, for example 0x1c. The newer form then answers
  `0x1f`, the older one `0x56`. The interrupt number is the kernel's at the time of the query. While the GPU has no
  active engine it is refused in the same way.
- **Why:** NVML shows "N/A" for `0x56`, which is right for a value the driver does not have. A stored interrupt number
  could outlive its vector when the GPU recovers from a PCI error.
- **Stock's likely reason:** guess: it has the data for all of them.
- **Suspect it when:** a row of the PCIe section of `nvidia-smi -q` shows "N/A" where stock has a value, or NVML has no
  interrupt number for a GPU whose engines do not run.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`bus_info_lookup`, `bus_info_list`).
- **Status:** open.

## Pascal `0xc0e1` ECC controls

### SD-148 — Volatile GP100 LTC ECC counts, nonzero ECC fault-address logs, and on Pascal the ECC counts of every memory but DRAM fail closed (`NV_ERR_NOT_SUPPORTED`)

- **Stock**: 580.178.04 `nv-kernel.o_binary`: `_nv044860rm` (`0xc0e10101`), `_nv045005rm` (`0xc0e1010a` on GP100), `_nv045111rm`/`_nv044836rm` (`0xc0e10103`/`0xc0e10104`), and `_nv044983rm` (`0xc0e10106`) report volatile GP100 LTC ECC counts and return tracked DRAM ECC fault addresses (`addressCount`, address list) even after SBE/DBE counters become nonzero. What stock answers to `0x2080b400`, `0x2080b402` and `0xc3e00101` on a Pascal GPU was never seen: its class lists there have no `0xc3e0` or `0xc3e1` (SD-117), and on a Tesla P40 nvidia-smi sent it `0xc0e10101`, `0xc0e10108` and `0xc0e10105` instead (issue 141).
- **nvdriver**: `fb_c0e1_get_ltc_ecc_counts` (`0xc0e1010a`) returns `NV_ERR_NOT_SUPPORTED` for all volatile queries (including GP100) and `fb_c0e1_get_ecc_counts` (`0xc0e10101`) answers with the DRAM counts and 0 LTC slices when `ltc_ecc_enabled` is true; `fb_c0e1_get_ecc_enabled_mask` (`0xc0e10108`) never sets bit 1 (LTC ECC on), which stock sets on GP100 with ECC, because nvidia-smi shows `N/A` for L2 only without it (the L2 counts of the InfoROM in `0xc0e10105` are not shown then either); `fb_c0e1_get_ecc_addresses` (`0xc0e10103`/`0xc0e10104`) and `fb_c0e1_get_latest_ecc_addresses` (`0xc0e10106`) return empty `status::OK` when `0x9a050c` was read validly and says ECC is off (stock has no fault-address records then), and otherwise only while live ECC is valid and relevant subpartition SBE/DBE counts are `0`, failing closed with `NV_ERR_NOT_SUPPORTED` when any relevant count is nonzero or the ECC state is unknown. With ECC on, these controls follow the same rule on every Pascal GPU (nvidia-smi asks them where `0xc3e0`/`0xc3e1` are listed, so on GP106, GP107 and GP108, SD-117): `0x2080b400` flags only DRAM (unit 9) as valid, and `0x2080b402` for every other unit and `0xc3e00101` return `NV_ERR_NOT_SUPPORTED`. `0xc3e10101` still answers with the DRAM counts, 4 L2 slices in its header and 0 in their entries: it has no flag for a count that is not known, and what NVML does with 0 slices there was not seen (with stock on a Tesla P100, 0 slices in `0xc0e10101` changed no row of `nvidia-smi -q -d ECC`). A GV100 still gets valid zeros for the same units, although nothing reads those counts there either.
- **Why**: Live GP100 LTC ECC registers and per-page ECC fault-address FIFOs are not yet wired in the kernel runtime, so returning `NV_ERR_NOT_SUPPORTED`, or 0 LTC slices and a clear LTC bit, avoids fabricating stale zero volatile LTC counts or zero `addressCount` responses once errors occur. The ECC-off empty replies use only the unmodified hardware `0x9a050c` reading, never an unread default or only the `disable_ecc=1` reporting override.
- **Stock's likely reason**: Guess: stock attaches IRQ-driven LTC ECC and fault-address tracking objects inside `OBJFB` on capable GPUs.
- **Suspect it when**: A GP100 query hits `0xc0e1010a` volatile counts with `ltc_ecc_enabled` or any ECC-enabled GPU with nonzero DRAM SBE/DBE counts queries `0xc0e10103`/`0xc0e10104`/`0xc0e10106` and receives `NV_ERR_NOT_SUPPORTED`. Or `nvidia-smi -q -d ECC` on a Tesla P100 shows `N/A` for the register file or L2, where stock shows a count.
- **Code**: `src/nvidia/src/rmapi/nvml_ctrl.rs` (`fb_c0e1_get_ecc_counts`, `fb_c0e1_get_ecc_addresses`, `fb_c0e1_get_latest_ecc_addresses`, `fb_c0e1_get_ecc_enabled_mask`, `fb_c0e1_get_ltc_ecc_counts`, `ecc_aggregate_keep_dram_only`, comments `stock divergence SD-148`), `src/nvidia/src/rmapi/gpu.rs` (`counts_dram_ecc_only`, `ecc_raw_enabled`, `c0e1_ecc_geometry`).
- **Status**: Open.

## Pascal `GR_GET_INFO`

### SD-209: Pascal `GR_GET_INFO` answers 8 clip rectangles on every board

- **Stock:** index 0 (`MAXCLIPS`) is 8 or 1 by a board property (`OBJGPU+0x541b`, `bIsQuadroGeneric`) that `_nv030821rm`
  takes from fuses and the VBIOS (`_nv033663rm` sets `0x1604` to 8 when set, 1 otherwise). Stock 580.178.04 answers 1 on
  two Tesla P100 (`10de:15f8`), and, emulated with the public trace and VBIOS, for a Tesla P40.
- **nvdriver:** `GpuFacts::gr_max_clips` derives `MAXCLIPS` from `brand_caps::QUADRO` (`brand_caps::from_attach`) across
  Maxwell, Pascal, and Volta (remaining VBIOS/PRI-fault brand-fuse differences are tracked in `SD-165`).
- **Why:** historically nvdriver did not wire `brand_caps::QUADRO` into `fill_gr_info`.
- **Stock's likely reason:** Guess: the value separates product classes of one chip.
- **Suspect it when:** a program on a pre-GSP GPU gets another clip rectangle limit than with stock (check `SD-165` if
  a Tesla board has VBIOS `OBJVBIOS+0x534` bit 1 clear or an unreadable brand fuse).
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`GpuFacts::gr_max_clips`, `fill_gr_info`).
- **Status:** Closed (derives `MAXCLIPS` from `brand_caps::QUADRO` in `fill_gr_info`).

### SD-207: the InfoROM checksum validation is decided when the InfoROM is read, and some layouts stay unknown

- **Stock:** `0x208f1105` (`_nv022589rm`, `_nv037399rm`, `_nv013769rm`) reads the flash at each call. It answers 2 when
  every file that the `ROM` object lists exists and every file has good block checksums and the size in its header, 3
  when not, and 1 when the flash cannot be read. Without a mounted file system the control is refused (0x56).
- **nvdriver:** on Maxwell, Pascal and GV100 it walks the files once, when an activation reads the InfoROM. Later damage is not
  seen until the InfoROM is read again (on Maxwell and Pascal, after the GPU is removed). It answers 3 only when a second walk
  agrees. It answers 0x56 for a failed read (stock: 1), for two current blocks that hold the same part, and for other
  layouts that the walk does not decide (`checksums` names them). Other chips keep 0x56.
- **Why:** the read takes many PROM accesses, and an unsure answer must not say that a card is sound or broken.
- **Stock's likely reason:** Guess: the control is a diagnostic, so it reads the flash as it is at that time.
- **Suspect it when:** `nvidia-smi --query-gpu=inforom.checksum_validation` shows `N/A` where stock shows a value.
- **Code:** `src/nvidia/src/gpu/gp100_inforom.rs` (`checksums`), `src/nvidia/src/rmapi/gpu.rs`
  (`subdevice_control_tail`, comment `stock divergence SD-207`).
- **Status:** open.

## Open-module UVM environment

### SD-270: a 610.43.03 libcuda's UVM file open takes 610 from its mapped `libcuda.so` name, before any negotiation or build-version probe

- **Stock:** a 610.43.03 user space talks to a 610.43.03 kernel stack. Its `/dev/nvidia-uvm` open creates the VA space with `UVM_INIT_FLAGS_MASK` 0x7 (`uvm_types.h:62-64`: 0x3 through 595.112.13, 0x7 from 610.43.02; stock `uvm_va_space.c:188/191/253`), i.e. the open module's UVM whose environment has `UVM_PAGEABLE_MEM_ACCESS`; `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION` (`0x101`) and its v2 (`0x13e`) answer `610.43.03`.
- **nvdriver:** `libcuda.so.610.43.03` sends no `NV_ESC_CHECK_VERSION_STR` (`0xd2`) ioctl number in its code, and its `/dev/nvidia-uvm` open (`0x337cc0`, called from library init `0x30d1f0`) can precede its `0x101`/`0x13e` build-version probe (or run without one; the only release-name sources are the mapped file and that probe, `#1592`). Even when the probe arrives first, the hint path accepted only 580/615/620/621, so a 610 process fell to the booted fallback (`driver_version=auto` on 580 GSP-RM: `current_build_major()` 580) -> `init_flags_mask` 0x3 -> proprietary UVM environment -> `UVM_PAGEABLE_MEM_ACCESS` 0 -> CUDA attribute 88 (`pageableMemoryAccess`) 0, and the HMM fault path is never entered (Xid 31 on the first write fault). Now, when `driver_version=auto` and `strict_version_check=0`:
  1. `nv_rs_uvm_open` reads the calling mm's mapped `libcuda.so.<version>` (`nv_rs_rmapi_detect_caller_lib_version`, before `nv_rs_rmapi_node_lock`, as the RM probe path already does) and `nv_rs_uvm_file_init` latches that major when the tgid has no explicit `0xd2` or hinted `0x101`/`0x13e` record (`Node::caller_lib_version_major`: same acceptance and gate as the hint). The probe order then no longer matters: an earlier probe hint, a later one or none names 610.
  2. 610 is accepted as a caller hint (`caller_hint_major_supported`: 580, 610, 615, 620, 621), so a later `0x101`/`0x13e` probe and the RM reply string name `610.43.03`; 610 is not a configurable 580/615/620/621 driver interface and stays below R620's `major >= 620` layout gate (`userspace_from_r620_for_caller`), its control sizes being the translated R610 ones.
  3. With `runtime_engines=1` a successful UVM open logs `nvidia_rs: UVM open caller_libcuda=<version|-> open_module=<0|1>` at debug level. With dynamic debug enabled and debugfs mounted at `/sys/kernel/debug`, run `echo 'func nv_rs_uvm_open +p' > /sys/kernel/debug/dynamic_debug/control` as root before the open.
  Pinned `driver_version=<version>` or `strict_version_check=1` ignore the caller's release (a 610 userspace then keeps the proprietary UVM environment); two different mapped `libcuda.so.<version>` files (ambiguous) and files not named `libcuda.so.<major>.<minor>[.<patch>]` give no caller major; explicit/hinted per-tgid records keep precedence over the mapped file.
- **Why:** stock 610 userspace chooses the open module's UVM from the release it was built for; nvdriver serves 610.43.03 userspace on the 580 GSP-RM path, where no profile says 610, so the release has to come from the process's own mapped libcuda when it opens UVM before negotiating.
- **Stock's likely reason:** its UVM and RM come from the same release, so the UVM open needs no release lookup beyond the running module's headers.
- **Suspect it when:** a 610.43.03 CUDA process's `cuDeviceGetAttribute(88)` reports 0 under a 580 GSP-RM with `driver_version=auto`, or a 610.43.03 build-version query reports the 580 fallback; the `UVM open` runtime log line shows which release and mask were latched.
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`nv_rs_rmapi_detect_caller_lib_version` exported), `kernel-open/nvidia/uvm_node.c` (`nv_rs_uvm_open`, `nv_rs_uvm_file_init(file, caller_version, len)`), `src/nvidia/kernel/uvm_node.rs` (`nv_rs_uvm_file_init`, `nv_rs_uvm_file_open_module`), `src/nvidia/kernel/rmapi_node.rs` (`negotiated_major_for_pid`), `src/nvidia/src/rmapi/node.rs` (`caller_lib_version_major`, `hint_caller_build_version`), `src/nvidia/src/rmapi/client.rs` (`caller_hint_major_supported`).
- **Status:** open.

## FIFO method event on pre-GSP GPUs

### SD-221: `0x20800301` for `FIFO_EVENT_MTHD` records nothing on pre-GSP GPUs

- **Stock:** 580.178.04 `_nv057625rm` keeps one action for each notifier of the subdevice. SINGLE or REPEAT while the
  action is not DISABLE is `INVALID_STATE`. The channel's non-stall interrupt then posts the event to the listeners.
- **nvdriver:** on GPUs without GSP-RM, but not on GV11B, notifier 0x23 with an event on the subdevice answers `OK` for
  DISABLE, SINGLE and REPEAT, and keeps no action, so a second SINGLE or REPEAT is also `OK`. A GV100 posts the event
  from the HOST engine's non-stall interrupt (`0x2100` bit 31), as stock does. Its GR and copy engine interrupts wake
  these listeners too, which stock does not do on a GV100. More than 10,000 interrupts in a row, within a second, that
  leave PFIFO pending mask it until an owner reopen, with an error in the log. A temporary rearm preserves the mask
  and the count. On success it schedules delivery of saved events even if all non-stall sources are masked. That mask
  is for the whole GPU: one channel that sends the method again before each read-back can stop these events for all
  programs. On the other GPUs that interrupt
  is not serviced. A GP102 wakes these listeners from its GR and copy engine interrupts only; on the rest only `0x20800308`
  wakes them. Other notifiers, and GV11B for each notifier, keep `INVALID_STATE`, also with an event.
- **Why:** the Vulkan and OpenGL libraries stop device creation when this control fails.
- **Stock's likely reason:** the action says if the next interrupt wakes the listener once, each time or not at all.
- **Suspect it when:** a Vulkan or OpenGL program sleeps in `poll` on a semaphore or fence that the GPU has passed.
- **Code:** `src/nvidia/src/rmapi/gpu.rs` (`CMD_SUBDEV_0301` arm), `src/nvidia/kernel/ga10x_events.rs` (`Gv100::top`).
- **Status:** open.

## Thermal instruction list

### SD-238: Native thermal execute v2 has partial opcode and cache coverage

- **Stock:** 580.178.04 `_nv058657rm` answers seven instructions in a first pass (loop at `0x5ce2c0`). Sensor count
  (`0x500`), target type (`0x101`), target index (`0x520`), provider type (`0x301`), provider index (`0x510`) and sensor
  range (`0x540`) come from a cache, but only when earlier queries have filled it (`0x5ce568..0x5ce5d0`). The live
  temperature (`0x1500`) comes from the data page shared with userspace, when the cache knows the sensor's target type
  and the page has a reading (`0x5ce2e8..0x5ce475`). The execution pass (`_nv058656rm`, `_nv059402rm`) runs the rest.
  It also handles instructions such as `0x530` and the temperature simulation instructions `0x555`, `0x556` and `0x559`.
- **nvdriver:** answers the same seven in its first pass, for its one GPU sensor and without earlier queries: the six
  static ones as from a filled cache, and the temperature from the driver's last reading, if it has one. It executes
  unimplemented instructions with `INVALID_ARGUMENT`, like unknown instructions.
- **Why:** the native handler covers the single GPU sensor used by thermal settings. It has no provider cache lifecycle
  or temperature simulation implementation.
- **Stock's likely reason:** guess: the same interface serves dynamic providers and clients that request simulation.
- **Suspect it when:** a caller puts one of the seven after a failing instruction on a cold cache and gets an answer, or
  requests an unimplemented instruction and sees `INVALID_ARGUMENT`.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`thermal_system_execute_v2`).
- **Status:** open.

### SD-4868: GM107 takes GPCCLK in `0x20809014`

- **Stock:** 580.178.04 `_nv057525rm` on GM107, executed offline, takes the domains `0x10`, `0x40`, `0x1000`,
  `0x4000`, `0x8000`, `0x10000` and `0x80000`, each alone. It refuses `0x1` with `INVALID_ARGUMENT`. The graphics clock
  is GPC2CLK, `0x1000`.
- **nvdriver:** takes the same seven and also `0x1`. The reply is stock's: each result is the clock asked, because the
  GM107 HAL changes nothing.
- **Why:** without the clock tables of the VBIOS (SD-157) our `0x20809064` names the graphics clock GPCCLK, `0x1`, and NVML
  asks with the name it was given.
- **Stock's likely reason:** guess: GPCCLK is not a clock domain that stock's GM107 clock manager has.
- **Suspect it when:** a caller expects `0x1` to be refused.
- **Code:** `src/nvidia/src/rmapi/maxwell_limits.rs` (`clock_of_domain`).
- **Status:** open.

### SD-4868b: GM107 reports two of stock's perf limits in `0x2080a079`

- **Stock:** 580.178.04 `_nv058435rm` gives the state of each limit from its arbiter: limits set by software, by the
  power and voltage policies and by the P-state in force.
- **nvdriver:** reports the rated TDP limit (`0x2a`, virtual P-state 2) and the applications clocks (`0x3d`, the rated
  clock of the VBIOS, as GPC2CLK like stock, or as GPCCLK when the clock tables were not read, SD-157). Every other limit that stock has reads as not set, and an id that stock does not have
  reads as unknown. A board whose VBIOS names no rated TDP P-state answers `INVALID_STATE` as before.
- **Seen by nvidia-smi:** it also asks for `0x36`, `0x43`, `0x51` and `0x52`. On an idle GTX 750 Ti stock reports `0x36`
  (P-state 1) and `0x43` (GPC2CLK 2586 MHz) as set. The text of `nvidia-smi -q` is the same when they read as not set.
- **Why:** nvdriver has no limit arbiter. It does not raise a GM107 above the rated clock, and it has no other limit to
  report.
- **Stock's likely reason:** not a shortcut of stock's.
- **Suspect it when:** NVML shows no reason for a limit that holds the clocks, or "Applications Clocks Setting" while the
  clocks are above the applications clocks.
- **Code:** `src/nvidia/src/rmapi/maxwell_limits.rs` (`limits_status`).
- **Status:** open.

## GP10x Boost 3.0 power-cap governor

### SD-3973: Standalone EMA-damped 40 Hz power-cap governor and 20 ms PMGR sampling

- **Stock:** 580.178.04 runs Boost 3.0 power-cap regulation inside the LS PMU falcon with VBIOS-configured power policies and `samplingPeriodms = 100` on `PMGR_PWR_CHANNEL_GROUP` (observed in GP102 mmiotrace L754551-L761790).
- **nvdriver:** `gp10x_boost3_governor` implements a host-side closed-loop `Boost3Governor` at 40 Hz (`BOOST3_TICK_INTERVAL_NS = 25 ms`) paired with `samplingPeriodms = 20` on the INA3221 `PMGR_PWR_CHANNEL_GROUP` RPC (matching the INA3221 `0x7407` 13.44 ms conversion cycle), a 15/16 EMA power filter (`ema_power_mw`), board-scaled [`Boost3PowerBands`] (`GP102` 250 W: 50 W hard overshoot, 3 W/bin drop, 4 W soft brake, 18 W deadband, 75 W fast-ramp / 65 W heavy-EMA headroom; `TESLA_P4` 75 W GP104: 15 W hard overshoot, 1 W/bin drop, 2 W soft brake, 5 W deadband, 20 W fast-ramp / 15 W heavy-EMA headroom), 48/32/12-tick holdoffs, and damped +1 bin / 200 ms climb under sustained heavy load vs crisp +2 bin / 25 ms climb under light/decode load. This PR lands the pure `no_std` core module standalone without runtime wiring; `Boost3Ladder` and runtime integration follow once the GP107 clock VBIOS modules (`#3845`) merge.
- **Why:** Running the host-side loop at 200 ms / 100 ms PMGR sampling allowed 200 ms overshoot bursts above the 250 W TDP on Tesla P40 (`10de:1b38`) prefill workloads. Tightening to 25 ms / 20 ms with EMA damping holds Tesla P40 at 0/53 and 0/51 samples above 250 W (peak 243/248 W, avg 189/194 W vs stock 189 W, core >= 1468 MHz). Scaling the margin bands proportionally for GP104 Tesla P4 (`10de:1bb3`, `60..=75 W` power cap) prevents the 250 W deadband/headroom thresholds from locking out fast ramp on a 75 W board.
- **Stock's likely reason:** the PMU falcon runs its own closed-loop power policy internally with sub-millisecond hardware visibility and does not depend on host RM round-trips.
- **Suspect it when:** sustained prefill workloads on GP102 or GP104 Tesla P4 read ~1-2% slower than stock at the power cap, or before runtime wiring connects `gp10x_boost3_governor` to `gp107_pmu` / `gp104_pmu_i2c`.
- **Code:** `src/nvidia/src/gpu/gp10x_boost3_governor.rs`.
- **Status:** open (standalone core module; runtime wiring follows `#3845`).

### SD-5596: Host-side fail-closed GP102 Boost 3.0 VBIOS admission gate

- **Stock:** In the GP102 (`10de:1b06`, 580.178.04) mmiotrace (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`, L753760-L761790 `PMGR_2A`/`PMGR_27`/`PMGR_28`, L808915-L809692 `VFE_EQU_MONITOR_SET`/`GET`, and `CLK_01` `dom[0]+0x24 = 0x000251c0`; summarized in `SD-3973`), stock RM serializes board-level sensor/power/clock descriptors into PMU BOARDOBJGRP RPCs and delegates power/thermal capping to the PMU falcon rather than enforcing a host-side admission gate with `Boost3Refusal` codes.
- **nvdriver:** `gp10x_boost3_vbios` parses and structurally validates the GP102 BIT `P` v2 (`+0x28`, `+0x2c`, `+0x50`, `+0x68`, `+0x98`) and DCB 4.1 (`I2C`/`EXTDEV`) tables on the host before enabling the host-side `SD-3973` governor (`gp10x_boost3_governor`), failing closed with `Boost3Refusal` on any truncated extent, bad DCB signature/stride, invalid/unset Power Policy `tgpPolicyIdx` (`+0x0a`) or non-`TOTAL_GPU` ch-0 target row, duplicate/conflicting INA3221 records, out-of-range sensor reference, fractional UFXP8.8 shunt (integer whole mOhm `<= 20` matching `Ina3221Config` and GP102 5.0 mOhm shunts), or out-of-bounds limit, and applying an `84 C` default target only when a passive Tesla P40 VBIOS explicitly omits a thermal policy target.
- **Why:** Host-side power/thermal cap regulation (`SD-3973`) needs verified board power limits, thermal targets, factory OC offset, `rel_vfe` index, and INA3221 I2C coordinates up front so malformed or unrecognized boards stay safely at rated P0 clocks without programming unverified PMGR or clock parameters.
- **Stock's likely reason:** Guess: Stock RM offloads policy enforcement to signed PMU firmware and does not run a host-side admission gate.
- **Suspect it when:** A GP102 board declines Boost 3.0 with a `Boost3Refusal` diagnostic code, or a passive Tesla P40 uses the `84 C` default thermal target when its VBIOS reports `GPU Target Temperature: N/A`.
- **Code:** `src/nvidia/src/gpu/gp10x_boost3_vbios.rs` (`Boost3VbiosConfig::from_rom`, `Boost3Refusal`).
- **Status:** open (standalone core parser paired with `SD-3973`; runtime wiring follows).


### SD-2373: GV100 compute preemption mode is opt-in and GFXP is refused

- **Stock:** 580.178.04 `_nv033514rm` accepts `0x20801210` for a channel or its TSG, stores the selected modes, then disables a live group, triggers and waits for preemption, writes the context header, and re-enables the group.
- **nvdriver:** With `v100_cilp=1` on GV100, the compute mode is stored per group and written to MAIN+0x84. A live group uses `Table::preempt_waited_group`, the shared waited-preemption and `with_group_disabled` path used by `0xa06c`, with the image write inside the stop bracket; the existing GR0 reset fence returns `BUSY_RETRY` before stopping a live group. A failed preemption writes nothing. A group without a MAIN image is not stopped and keeps its mode for the first image creation. While the image is being retired, the request returns `STATE_IN_USE` and changes nothing. Non-WFI GFXP requests are refused because nvdriver does not allocate the required preemption buffers.
- **Why:** The option is opt-in because only one card was tested: a Tesla V100-PCIE-16GB at `f091c742` (#2373). The later changes (one lookup of the image, no stop of a group without an image) are not tested on a card. The default preserves the previous range-check-only reply and makes no context-image access.
- **Stock's likely reason:** The graphics preemption mode needs context-save buffers that this implementation does not allocate.
- **Suspect it when:** A live `0x20801210` request returns the preemption or re-enable error, `MAIN+0x84` remains stale, or a first-image write logs bring-up note `0x43490001`.
- **Code:** `src/nvidia/src/rmapi/channel.rs` (`set_ctxsw_preemption_mode`, `preempt_waited_group`, `preempt`, `with_group_disabled`, `Engine::preempt_group`); `kernel-open/nvidia/gpu_owner.c` (`v100_cilp`).
- **Status:** open.

---

## Interrupts and MMU Faults

### SD-2209 — GV100 services non-replayable MMU faults via PRI latch (`0x100e4c..0x100e60`) instead of hidden-BAR2 fault buffer 0

- **Stock**: 580.178.04 `nv-kernel.o_binary` (`kgmmuFaultBufferLoad_GV100`, `kgmmuServiceNonReplayableFault_GV100`, `kgmmuServicePriFaults_GV100`, `analysis/closed-driver-580/memory.md:245-247` [T][D]). Stock maps non-replayable fault buffer queue 0 (`0x100e24..0x100e34`) at hidden BAR2 `0x2000000`, enables `0x100a2c` bits 31 (`OTHER_FAULT_NOTIFY`), 29 (`NONREPLAYABLE_FAULT_NOTIFY`), and 30 (`NONREPLAYABLE_OVERFLOW`), copies buffered packets into a shadow queue for UVM/RM handling (`kgmmuServiceNonReplayableFault_GV100`), and falls back to the PRI fault latch (`0x100e4c..0x100e60`, `kgmmuServicePriFaults_GV100` `bNonReplayBufDis` path) whenever buffer 0 is disabled (or for BAR1/BAR2/IFB/PRI faults).
- **nvdriver**: Keeps GV100 non-replayable fault buffer queue 0 (`0x100e34` bit 31) disabled, enables `NV_PMC_INTR_0` `PMC_BIT_HUB` (`bit 9`) plus `NV_PFB_NISO_INTR_EN_SET` (`0x100a2c`) bits `31 | 29` (`GV100_HUB_NON_REPLAYABLE_INTR_MASK`), and drains latched faults directly from `0x100e4c..0x100e60` into the per-GPU deferred Xid 31 RC worker (`FatalFaultBatch` -> `nv_rs_pgraph_rc_work_fn` -> `rc_recover_by_instance`).
- **Replayable notification**: Stock 580.178.04 `nvidia-uvm.ko` [D] (`schedule_replayable_faults_handler`, `uvm_parent_gpu_replayable_faults_isr_unlock`, Pascal enable/disable HAL inherited by Volta) masks notification before queuing the bottom half and re-enables it under the ISR lock. The Volta clear HAL is a no-op for this level notification. Built-in UVM now enables queue 1 bit 27 when idle and masks it in the HUB thread before the storm check. The worker drains the queue, enables bit 27, and rechecks for arrivals. It polls during drain retries or when HUB IRQ delivery is unavailable. Stock UVM controls bit 27 while it owns the ring.
- **Why**: Matches stock's `kgmmuServicePriFaults_GV100` `bNonReplayBufDis` recovery contract without allocating and wiring the full hidden-BAR2 fault buffer 0 + RM shadow ring + UVM `nvUvmInterfaceGetNonReplayableFaults` bridge: while HUB notifications remain armed, a non-replayable fault wakes the threaded IRQ handler, which records the faulting instance pointer before W1C-clearing `VALID`, and the deferred RC worker resolves whether that channel instance is still live, runs Xid 31 RC recovery, and logs unattributable faults. (If a HUB latch stays stuck and the storm breaker masks `PMC_BIT_HUB`, or HUB is temporarily masked while the deferred RC ring has no capacity, later faults cannot wake the handler through that mask until HUB is restored.)
- **Stock's likely reason**: Guess: stock uses fault buffer queue 0 so UVM can service recoverable non-replayable faults (such as CE copy-engine faults on managed memory) in batches without losing packets when multiple engines fault concurrently before RM reads the single-entry PRI latch.
- **Suspect it when**: A GV100 workload triggers a burst of simultaneous non-replayable faults across multiple engines (only the PRI latch's active entry is preserved while `MMU_FAULT_STATUS.DROPPED_*` bits record overflows) or expects UVM to migrate/service recoverable CE non-replayable faults rather than RC-recovering the channel with Xid 31.
- **Code**: `src/nvidia/src/gpu/gv100_irq_service.rs` (`GV100_HUB_NON_REPLAYABLE_INTR_MASK`, `StormGuardedServicer::thread_service_into_with_sink`), `src/nvidia/kernel/rmapi_engine.rs` (`queue_gv100_non_replayable_mmu_fault`, `rearm_replayable_fault_irq`, comment `stock divergence SD-2209`).
- **Status**: Open for non-replayable queue 0. NVD-1088 closes the GV100 queue 1 idle polling divergence while HUB IRQ delivery is available.

### SD-5265: a TEX exception of Maxwell and Pascal is not reported, and its error register is not reset

- **Stock:** 580.178.04 stops the channel with Xid 13 for bit 0 (TEX, `_nv032540rm`) and bit 3 (`_nv032522rm`) of
  `TPC+0x508` on Maxwell and Pascal. It sets bit 30 of `TPC+0x224` (for each of two pipes, chosen with `TPC+0x2c4`) or
  `TPC+0x48c`. GV100 has a stub for both. On a GP102 its start-up enables both registers.
- **nvdriver:** both bits only name the TPC in the exception log. The channel goes on and neither register is reset,
  so the error can stay pending. Of the Pascal chips only the start of a GP104 enables both (`gp106_gr_init::init`);
  `gp100_gr_init::init` would, but has no caller. PE, MPC and the SM errors are handled on all these chips.
- **Why:** not built yet.
- **Stock's likely reason:** not applicable.
- **Suspect it when:** a Maxwell or Pascal program waits for ever and the exception detail names a TPC without a warp ESR, or
  graphics interrupts are masked as stuck after such an exception.
- **Code:** `src/nvidia/src/gpu/gv100_irq_service.rs` (`TPC_EX_UNITS`, comment `stock divergence SD-5265`).
- **Status:** open.

### SD-5265b: a graphics error register that can't be read is no error, is read again and is not written back

- **Stock:** 580.178.04 reads a graphics error register once and takes the word as it is, without a test for a fault
  word: each set bit is an error, and the word goes back with bit 30 set (`_nv032471rm` and its handlers).
- **nvdriver:** a failed read, all ones and a PRI fault word (`0xbad0xxxx` to `0xbadfxxxx`) all count as "unread", never
  as 0 or as error bits (`read_word`). So does a chip id that names no Maxwell, Pascal or Volta chip,
  for example 0 (`read_chip`); the note then gives `0xa00`.
  - The scan goes on around the unread register. Without the mask of the GPCs (`0x400118`) or the word of a GPC
    (`GPC+0x2c90`) it reads all that is behind it. Without the word of a TPC (`TPC+0x508`) it reads the SM registers.
  - The sweep is tried again while a register is unread, up to four times (`SWEEP_ATTEMPTS`). Each attempt reports the
    errors that it read, with the context that it read, and clears only those. Without the context or the chip it
    reads, reports and clears no error, unless it is the last one. An SM of a GV100 has a warp ESR and a global ESR. If
    one of them is unread and the other one can be just an MMU_NACK (warp ESR `0x20`, or of the fatal global bits only
    "multiple warp errors"), the attempt reports nothing of the two and clears neither. The last attempt reports and
    clears what it has. Else the read one is reported and cleared at once. If the chip id is still unread then, no SM register
    and no MPC error register (`TPC+0x430`, `0x419c30`) is written, as each chip has others or another start-up value.
    Their errors are not reported then, because each pass would report them again. They keep the exception up, and the
    same interrupt sweeps again, up to 64 times, with a new read of the chip id. If the id does not answer in that time (a few milliseconds), the storm breaker turns the PGRAPH interrupt off
    until the next recovery of a channel or start of the GPU. The MSI thread of a GP102 (`gp102_events.rs`) serves the
    error eight times and then leaves PGRAPH off until a check, every 200 ms, finds the error gone. The forced sweep of
    a recovery writes none of them either. That recovery does not reset the graphics
    engine of a shared GPU while bit 21 of `PGRAPH_INTR` is up, but the reset for a channel that is alone on it takes
    the error with it, and only the note below names the chip id.
  - A failed attempt does not turn the front end's FIFO access (`0x400500` bit 0) on. The next attempt or pass that
    clears `PGRAPH_INTR` or finds it at 0 does it. If `0x400500` itself is unread, it is not written, and a later pass
    does the write. After the last attempt of an interrupt the note below names it. The worker then polls every 5 ms until
    the write is done. If the storm breaker turned the PGRAPH interrupt off, the next recovery does the write.
  - `PGRAPH_INTR` (`0x400100`) can answer a fault word too, as during a reset of GR0. It is then no interrupt and is not
    written back. If the last attempt of the interrupt thread still reads one, only the PGRAPH interrupt is turned
    off, and PFIFO and HUB stay on.
  - The last attempt reports without a context if that is still unread, and no channel is stopped then. It also clears
    what can't be read, so that the storm breaker does not turn the interrupt of the whole GPU off. Note `0x49520008`
    gives the address of an unread register.
  - The function that resets the error register of a unit first adds the error that it shows to the report
    (`reset_hww`). So an error of a unit behind an unread word is an Xid 13, as long as its own register can be read.
    The forced sweep of a recovery resets every unit; there a readable `PGRAPH_EXCEPTION` decides which unit outside
    the GPCs has an error.
  - The recovery of a channel leaves what it can't read to the interrupt, and does not reset the graphics engine then.
    Its last attempt clears everything if the context that it reads is of the channel or group that it recovers, or
    if it reads that no context is loaded (a channel with an SM error does not switch out, so what is left is of a
    channel that is torn down; else the next channel is stopped for it), or without a bound interrupt
    (Maxwell, `live_pci_irq=0`, or a registration that failed). It does not count on the MSI thread of a GP102, which
    can be off. A context that can't be read leaves the error. Each attempt reports its errors with its own context. The
    last attempt's context decides only for what is still unread, so an error of another channel that stayed unread
    until then is cleared without an Xid. The one attempt at the end of the recovery also leaves an unread register to
    the interrupt, which is turned on for it.
  - An unread register is not written back. The error register of a unit gets its start-up value with bit 30 instead, in
    any attempt, if a word that was read names its unit. If that word is unread too, it gets the value only in the last
    attempt and only if the unit is known to exist. The two ECC status words of a GP100's TPC (`TPC+0x6b8`, `TPC+0x4a0`) are the exception: only their
    own bits are known to clear them, so an unread one gets no write. If it can never be read and keeps the exception
    up, the storm breaker turns the PGRAPH interrupt off.
- **Why:** the word is an error code of the bus. Taken as it is, it stops a channel that did nothing wrong. Written back,
  it sets unrelated bits. We also visit three PPCs of each GPC with a PES error, and a GPC can have fewer.
- **Stock's likely reason:** guess: it visits only units that exist and does not expect the read to fail.
- **Suspect it when:** a graphics exception comes back at once and its error register could not be read before, or a
  program waits for ever after note `0x49520008`.
- **Code:** `src/nvidia/src/gpu/gv100_irq_service.rs` (`read_word`, `reset_hww` and
  `clear_pgraph_exceptions_capturing`, comments `Stock divergence SD-5265b`).
- **Status:** open.

### SD-5265c: a shader trap stops the channel with Xid 13, not Xid 43

- **Stock:** for the global ESR bit 5 (`BPT_PAUSE`) alone, the SM handler of 580.178.04 (`_nv032533rm`, `_nv032714rm`)
  logs nothing and stops nothing. It tells the debugger session of the program. libcuda has one and asks for a reset of
  its channel (control `0x906f0102`), and `_nv019340rm` logs that as Xid 43. On a V100 a `trap` gave one Xid 43 in three
  of three runs.
- **nvdriver:** the interrupt itself stops the channel, with Xid 13. It sends no event to the debugger session, and
  `0x906f0102` is `NOT_SUPPORTED`. The error notifier of the channel gets 13. CUDA returns 719 with both drivers.
- **Why:** the events and the reset control are not there yet. The number 43 alone would say that a program asked for the
  reset. Without the stop the kernel never ends, because no one is told.
- **Stock's likely reason:** guess: a debugger must be able to look at the SM and let it run on.
- **Suspect it when:** a tool that reads the Xid or the error notifier expects 43, or a debugger waits for a trap event.
- **Code:** `src/nvidia/src/gpu/gv100_irq_service.rs` (`SM_HWW_GLOBAL_ESR_FATAL_MASK`, comment
  `stock divergence SD-5265c`).
- **Status:** open.

### SD-239: Tesla P4 (GP104) subdevice non-stall events accept OS events only

- **Stock:** 580.178.04 `eventConstruct_IMPL` accepts kernel-callback non-stall events (`0x78`/`0x7e`) and engine indices beyond the GP104 PF dispatch table.
- **nvdriver:** `Source::SubdeviceOsNonstall` (used for Tesla P4 `10de:1bb3`) returns `NOT_SUPPORTED` for non-stall registrations with `callback_fn != 0` or indices without a `gp104_nonstall::event_slot` mapping, before publishing the event.
- **Why:** the GP104 PF non-stall IRQ dispatcher delivers OS event records only and routes only the nine GP104 engine slots plus FIFO method notifications.
- **Stock's likely reason:** stock's unified `IntrService` table handles kernel callbacks and broader engine lists on every chip.
- **Suspect it when:** a kernel client on Tesla P4 gets `NOT_SUPPORTED` when registering a `FLAG_NONSTALL_INTR` callback or an unrouted engine index.
- **Code:** `src/nvidia/src/rmapi/event.rs` (`Source::SubdeviceOsNonstall`, `Table::construct`), `src/nvidia/src/rmapi/gpu.rs` (`event`).
- **Status:** open.

### SD-5148 — Cross-IRQ repeating `PFIFO_INTR_SCHED_ERROR` (`0x0c`/`0x0d`) 4-pass Xid 8 escalation and 16-pass `PMC_BIT_PFIFO` quarantine

- **Stock:** 580.178.04 `nv-kernel.o_binary` (`_nv028072rm` / `_nv028265rm`, `dev_fifo.ref` [D]). Stock triggers Xid 8 RC recovery (`ROBUST_CHANNEL_FIFO_ERROR_IDLE_TIMEOUT`) on `PFIFO_SCHED_ERROR_CTXSW_TIMEOUT` (`0x0a`), and acknowledges `RL_REQ_TIMEOUT` (`0x0c`) and `NEW_RUNLIST` (`0x0d`) per interrupt without a cross-IRQ 4-pass Xid 8 escalation counter or a 16-pass `PMC_BIT_PFIFO` circuit-breaker quarantine.
- **nvdriver:** `StormGuardedServicer::account_acknowledged_pfifo` tracks matching `PFIFO_INTR_SCHED_ERROR` (`0x0c` or `0x0d`) passes without intervening non-`SCHED_ERROR` PFIFO progress (unrelated IRQ passes, including PGRAPH-only passes, preserve the streak, so matching PFIFO passes need not be consecutive overall IRQs). It escalates once to Xid 8 RC recovery at `PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD` (`4` passes) using a valid `FECS_CURRENT_CTX` (`bit 31 = VALID` and non-zero instance pointer) as a heuristic candidate hint, and quarantines only `PMC_BIT_PFIFO` out of `active_mask` at `PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD` (`16` passes) while leaving `PMC_BIT_PGRAPH` and `PMC_BIT_HUB` armed. A full fatal-fault sink or unreadable/invalid `FECS_CURRENT_CTX` defers Xid 8 emission beyond streak 4 (and a full sink or invalid context through streak 16 can quarantine `PMC_BIT_PFIFO` without recording Xid 8); a deferred PBDMA fault delays quarantine beyond streak 16 until a new counted scheduler error arrives on a non-deferred pass. **Not yet active in the live kernel driver:** `IrqContext::load_servicer` (`src/nvidia/kernel/rmapi_engine.rs`) currently initializes the four scheduler-error fields to their zero defaults (`..StormGuardedServicer::new(0)`) and does not persist them back after servicing, so each live kernel IRQ starts at streak `0` and counts at most `1` (neither Xid 8 at 4 passes nor `PMC_BIT_PFIFO` quarantine at 16 can fire in `nvidia_rs.ko` until persistence is wired).
- **Why:** On Pascal/Volta hardware, a wedged runlist or context-switch stall can clear `PFIFO_INTR_0` bit 8 cleanly inside a single pass and immediately re-assert `0x0c`/`0x0d` on the next IRQ (evading the single-pass storm breaker). Bounded cross-IRQ escalation (4 passes) gives transient runlist churn time to clear before invoking RC recovery, while the 16-pass `PMC_BIT_PFIFO` quarantine prevents an unbounded IRQ livelock if teardown cannot confirm while keeping PGRAPH and HUB fault delivery operational.
- **Stock's likely reason:** Guess: stock's full RM scheduler/runlist watchdog handles persistent `RL_REQ_TIMEOUT`/`NEW_RUNLIST` conditions through timed runlist preemption retries and RC timers rather than a per-IRQ pass counter.
- **Suspect it when:** Once cross-IRQ persistence is wired into `IrqContext`, a workload generates 4+ consecutive `RL_REQ_TIMEOUT` (`0x0c`) or `NEW_RUNLIST` (`0x0d`) PFIFO interrupts without intervening PFIFO completions and unexpectedly trips Xid 8 RC recovery or masks `PMC_BIT_PFIFO` (`stuck_mask & PMC_BIT_PFIFO != 0`) while PGRAPH/HUB remain active.
- **Code:** `src/nvidia/src/gpu/gv100_irq_service.rs` (`PFIFO_REPEAT_SCHED_ERR_RC_THRESHOLD`, `PFIFO_REPEAT_SCHED_ERR_QUARANTINE_THRESHOLD`, `StormGuardedServicer::account_acknowledged_pfifo`, `StormGuardedServicer::thread_service_into_with_sink`, comments `stock divergence SD-5148`); `src/nvidia/kernel/rmapi_engine.rs` (`IrqContext::load_servicer`, currently zero-defaulted without cross-IRQ persistence).
- **Status:** open — logic exists in `StormGuardedServicer` only and has no effect in the live kernel driver yet; cross-IRQ state persistence in `IrqContext` is deferred to a follow-up PR (update this entry when that follow-up lands).


### SD-5505: the steps of a memory clock switch are refused where no compared script of stock shows them

- **Stock:** 580.178.04 builds a PMU script for each memory clock switch. It has more parts than the 1,149 scripts that
  were compared: for example other values of some strap bytes, a vendor sequence, a registry override of the training,
  and EDC on more types of board.
- **nvdriver:** `memory_switch_steps` gives a reason (`SwitchRefusal`) and no step when a board, a register or the state
  needs such a part. With `UnflaggedBits` it also refuses a register that holds another value than stock writes, in a
  field that no row of the board uses. What stock does in that case is not known.
- **Why:** a wrong step in a memory clock switch can stop the card, and these parts have no comparison with stock.
- **Stock's likely reason:** stock supports all boards.
- **Suspect it when:** a caller gets a `SwitchRefusal` for a switch that stock can do.
- **Code:** `src/nvidia/src/gpu/vbios_memclk/switch.rs` (`SwitchRefusal`, comment `stock divergence SD-5505`).
- **Status:** open. Nothing calls the calculation yet.

### SD-5226: the memory clock calculation refuses what was not compared with stock

- **Stock:** 580.178.04 computes the values of a memory clock from the VBIOS (`_nv019852rm`, `_nv019859rm`). The search
  for the DRAM PLL has no end but the PLL limits. Between the highest clock of the reference PLL and the lowest one of
  the DRAM PLL it can search the doubled clock and use P = 2. A clock row can also ask for the integer-only reference PLL.
- **nvdriver:** `memory_clock_words` gives no values, only a reason, for the last two (`BetweenPlls`, `IntegerPll`), and
  when the search needs more than 1,048,576 steps (`SearchLimit`). The PLL limits of the Maxwell and Pascal images that
  we have need at most 14,718.
- **Why:** no recorded memory script has these two paths. The search must end in a known time also with a damaged VBIOS.
- **Stock's likely reason:** not known.
- **Suspect it when:** a caller gets one of these three reasons for a clock that stock can set.
- **Code:** `src/nvidia/src/gpu/vbios_memclk.rs` (`pll_words`, `dram_search`, `SEARCH_LIMIT`).
- **Status:** open. Nothing calls the calculation yet.

### SD-5463: a memory strap without any CAS latency gives no memory clock

- **Stock:** 580.178.04 `_nv045776rm` stops a memory clock switch when the timing entry of the clock row has no CAS
  latency (CL) but another row of the strap has one. If no row of the strap has a CL, it goes on.
- **nvdriver:** `memory_clock_words` refuses each clock row whose timing entry has no CL (`NoTiming`).
- **Why:** timings of zero are of no use. No VBIOS image that we have has a strap without any CL.
- **Stock's likely reason:** not known.
- **Suspect it when:** a caller gets `NoTiming` for a clock that stock can set.
- **Code:** `src/nvidia/src/gpu/vbios_memclk.rs` (`memory_clock_words`, comment `stock divergence SD-5463`).
- **Status:** open. Nothing calls the calculation yet.

### SD-3840: GP102 MCLK PMU SEQ scripts omit PDISP vblank wait and profiler stamps

- **Stock:** In the 580.178.04 headless GP102 MCLK traces (`reports/original-mmiotrace-gp102-mclk-p0/mmiotrace.txt`,
  GTX 1080 Ti cycle 1, and the Tesla P40 `10de:1b38` 580.178.04 capture), stock embeds `0x0002_0034` PMU profiler
  stamp opcodes around `FB_STOP` in SEQ scripts; display-equipped GP106/GP102 traces with active scanout additionally
  include PDISP vblank wait opcodes (`0x62c000`, matching `gp106_mclk` documentation) that are absent in headless traces.
- **nvdriver:** `gp10x_mclk_p0` builds headless SEQ scripts (`build_seq1_init_p8`..`build_seq4_p5_to_p8`,
  `build_p40_seq1_init_p8`..`build_p40_seq3_p0_to_p8`) without the PDISP vblank preamble and strips `0x0002_0034`
  profiler opcodes (matching `gp106_mclk`).
- **Why:** compute/headless GP102 transitions (including Tesla P40, which has no display engine) cannot wait on a
  non-existent display head, and `0x0002_0034` is purely an RM timing-profiler annotation that is unnecessary for
  hardware MCLK switching.
- **Stock's likely reason:** stock synchronizes desktop MCLK switches with active scanout vblank to avoid display
  underflow flicker and logs PMU SEQ step latency through its internal profiler ring.
- **Suspect it when:** a GP102 card with an active display scanout flickers during an MCLK transition, or an offline
  tool compares raw SEQ words against a stock capture without filtering `0x0002_0034` or display-head waits.
- **Code:** `src/nvidia/src/gpu/gp10x_mclk_p0.rs` (`build_seq1_init_p8`, `build_p40_seq1_init_p8`..`build_p40_seq3_p0_to_p8`).
- **Status:** open.

### SD-3840b: GP102 MCLK driver-side thermal guard policy (`ThermalGuard`)

- **Stock:** 580.178.04 relies on PMU/hardware thermal slowdown controllers and RM P-state arbitration tied to VBIOS thermal limits (90 C slowdown / 91 C shutdown-adjacent threshold on GP102) rather than a standalone host-driver MCLK step-down streak counter or persistent hard latch.
- **nvdriver:** `gp10x_mclk_p0::ThermalGuard` implements and unit-tests an explicit driver-side fail-closed MCLK policy for 1-second telemetry samples (standalone in `nv-rs-core`; runtime worker integration is tracked separately and not yet wired in this PR): 3 consecutive samples at `>= 90 C` (or an explicit lower override) request stepping DRAM back to P8 and holding a 30-sample cooldown at or below `trip_c - 6 C` (`<= 84 C` at the default `90 C` trip, e.g. `<= 80 C` with an `86 C` override); a single `>= 91 C` reading or invalid/uninitialized sensor (`None` from cleared validity bits `[30:29]`, PRI/bus fault, or outside `-40.0..=125.0 C` in canonical `thermal_power::die_temperature_celsius`; GA10x/GSP `0x2080_0513` telemetry retains its `1..=150 C` unsigned filter via `hwmon_telemetry::gsp_valid_temp_c`) persistently hard-latches P0 denial until reload; and any failed step-down/restore while not at baseline signals runtime retirement so teardown runs the readback-gated last resort.
- **Why:** establish a tested fail-closed thermal policy ahead of runtime MCLK worker wiring while full VBIOS thermal policy arbitration is still being built.
- **Stock's likely reason:** stock coordinates thermal throttling across PMU thermal policies and RM perf-level arbitration directly inside the full RM/PMU stack.
- **Suspect it when:** once wired into the runtime MCLK worker, a GP102 card steps MCLK down to P8 after 3 seconds at the effective trip threshold (`90 C` default), stays at P8 for 30 seconds after cooling to `trip_c - 6 C` (`84 C` default), stays locked at P8 after a transient thermal sensor read failure (`>= 91 C` or `None`), or retires the runtime after a failed thermal restore.
- **Code:** `src/nvidia/src/gpu/gp10x_mclk_p0.rs` (`ThermalGuard`, comments `stock divergence SD-3840b`).
- **Status:** open (standalone policy implemented and tested; runtime integration pending).

### SD-3840c: GP102 MCLK host-side PRI-error rejection on FBPA training status and register samples

- **Stock:** In 580.178.04 GP102 MCLK PMU SEQ scripts, the in-sequencer `NV_PMU_SEQ_POLL_CONTINUE_OPC` (`0x0003_0015`) training polls mask `0x0090_0974 + fbp * 0x4000` with `0x0f` / `0x0c`, so a PRI bus fault word such as `0xbadf_1100` (whose low nibble is `0`) satisfies `st & mask == 0` inside the PMU sequencer; RM relies on sequencer timeout/status and separate fault handling rather than checking every host register sample with `is_pri_error`.
- **nvdriver:** While keeping the stock PMU SEQ poll masks byte-identical (`0x0f`/`0x0c`) so `FB_STOP` is never left stuck asserted, `gp10x_mclk_p0` enforces host-side fail-closed rejection via `checked_sample` / `training_passed` (rejecting `0xbadf_xxxx` and `0xffff_ffff` even when low bits match) and requires `FLCN_OK` (`seq_rpc_status == 0`) in `P0EntrySample` and `P8RecoverySample` before declaring P0 entry or P8 recovery complete.
- **Why:** security and hardware safety hardening — a PRI bus fault during or after an MCLK transition must never be mistaken for a successful `0` training readback and cause the driver to lower the logic rail or replay `SEQ3` from a faulted state.
- **Stock's likely reason:** stock assumes the PCIe/BAR0 fabric is healthy during routine P-state transitions and handles GPU-fallen-off-the-bus conditions in higher-level RM fault paths.
- **Suspect it when:** a synthetic test or faulted BAR0 read returning `0xbadf_1100` on `0x0090_0974` is rejected by `training_passed` / `mclk_p0_entry_ready` / `mclk_p8_recovery_complete` instead of passing the low-nibble mask.
- **Code:** `src/nvidia/src/gpu/gp10x_mclk_p0.rs` (`checked_sample`, `training_passed`, `mclk_p0_entry_ready`, `mclk_p8_recovery_complete`, comments `stock divergence SD-3840c`).
- **Status:** intentional safety hardening.
### SD-5166: Unconfirmed GSP-RM device/root FREE retires mirrors and tracks pending roots for retry

- **Stock:** 580.178.04 (`rmapiFreeWithSecInfo` / `NV_RM_RPC_FREE`) tears down RM client/device state synchronously on `RM_FREE` and does not maintain a separate host-side `RetiredTree` or `PendingRootTable` retry queue.
- **nvdriver:** When a GSP-RM `0x80` device `FREE` has no definite firmware answer (`Err(_)` or `ST_TIMEOUT`, `leaves_retired`), `free_device` retires the device subtree (`mark_retiring`, marking VA-space entries retained and retiring channels from host RC lookups) instead of keeping it live, whereas a definite non-gone refusal (such as `ST_BUSY_RETRY`) drops the mirrors via `drop_tree(..., false, m)`. When a client root `FREE` is not confirmed (including `ST_BUSY_RETRY`), `free_client` records the root in `PENDING_ROOTS` (falling back to a retired `CLASS_ROOT` mirror when full) while retiring remaining live devices, allowing handle reuse and later `free_client`/`close` retries via `retry_retained_client_free`.
- **Why:** Prevents a single transient GSP-RM `FREE` failure from permanently wedging handle reuse or stranding firmware clients across close/teardown.
- **Stock's likely reason:** Guess: stock's kernel RM shares the client/device resource database directly with its RPC transport and relies on synchronous GSP-RM teardown rather than a separate host mirror table.
- **Suspect it when:** A client experiences `ST_BUSY_RETRY` on repeated `FREE` after a GSP timeout or retained mirrors accumulate until client close.
- **Code:** `src/nvidia/kernel/gsp_route.rs` (`free_device`, `mark_retiring`, `free_client`, `retry_retained_client_free`, comment `Stock divergence SD-5166`).
- **Status:** open.

### SD-3845: ClockThermal zeroes extended GPU thermal device bytes where stock capture contains nonzero padding

- **Stock:** In the captured 580.178.04 GP107 PMU `THERM_DEVICE` (`BOARD_OBJ_GRP` class `0x22`) payload `group_14_22_03c4b0.bin` (verified in `gp107_clock_thermal::tests::gp107_clock_thermal_matches_stock`), byte offsets `6..=8` and `0x0a..=0x17` inside the single type-1 GPU thermal device row carry nonzero bytes outside the active type-1 fields. Based on the type-1 descriptor layout, those nonzero bytes are inferred to be uninitialized storage carried over from the caller's buffer rather than populated fields.
- **nvdriver:** `gp107_clock_thermal::ClockThermal::serialize_devices` zeroes the entire `DEVICE_GROUP_BYTES` buffer (including row offsets `6..=8` and `0x0a..=0x17`) before writing the type-1 GPU thermal device record.
- **Why:** deterministic, zero-initialized kernel payloads avoid leaking stack/heap bytes into PMU DMEM and make offline golden comparisons reproducible.
- **Stock's likely reason:** stock PMU firmware ignores trailing bytes beyond the type-1 device fields.
- **Suspect it when:** a future Pascal board or PMU firmware version inspects extended bytes in a type-1 `THERM_DEVICE` entry.
- **Code:** `src/nvidia/src/gpu/gp107_clock_thermal.rs` (`ClockThermal::serialize_devices`).
- **Status:** open.

### SD-3845b: `gp107_boost::State::control` returns `NOT_SUPPORTED` for finite 1–3600 s CUDA boost requests

- **Stock:** 580.178.04 `_nv050336rm` (`NV2080_CTRL_CMD_PERF_BOOST`) accepts both permanent (`0xffffffff`) and finite (`1..=3600` seconds) `ACQUIRE_CUDA` boost requests.
- **nvdriver:** `gp107_boost::State::control` supports permanent `ACQUIRE_CUDA` (`0xffffffff`) and `CLEAR_CUDA` (`0`), returning `NvStatus::INVALID_ARGUMENT` for durations above `3600` seconds (matching stock) and `NvStatus::NOT_SUPPORTED` for finite `1..=3600` second acquisitions.
- **Why:** compute workloads (CUDA/Strata) use permanent boost leases held across context lifetime; finite wall-clock timer leases are deferred to avoid introducing untimed or unexercised countdown expiry paths before the runtime wiring lands.
- **Stock's likely reason:** stock exposes finite-duration boost hints for short-lived workstation/display burst clients alongside permanent compute leases.
- **Suspect it when:** a userspace client calls `NV2080_CTRL_CMD_PERF_BOOST` with `ACQUIRE_CUDA` and a finite `1..=3600` s duration and fails with `NV_ERR_NOT_SUPPORTED`.
- **Code:** `src/nvidia/src/gpu/gp107_boost.rs` (`State::control`).
- **Status:** open.

## GP102 Tesla P40 LPWR/PG RPC builders and post-GR idle ordering

### SD-4778: Standalone GP102 P40 LPWR/PG RPC module and deferred post-GR idle entry

- **Stock (with source):** 580.178.04 (`nv-kernel.o_binary` `_nv050686rm` `0x8fd3ea..0x8fd423` for `0x0000_d2f0` idle threshold [D], plus the 2026-12-27 Tesla P40 `10de:1b38` VBIOS `86.02.4E.00.01` capture `p40-mclk-mmiotrace-20261227/mmiotrace.txt` `L760119..L761594` for LPWR/PG init, thresholds, and idle masks and `L874154` for PERF `0x13/0x0a` P8 notify [O]; raw 1.38 GB trace kept off-tree) initializes PMU LPWR (`0x06/0x00`, `0x06/0x19`, `0x06/0x13`, `0x06/0x01`, `0x06/0x20`, `0x06/0x02`) and PG (`0x03/0x06`, `0x03/0x09`, `0x03/0x12`) controllers for GR-RPPG (`ctrl 0`, idle mask `0x0124_022c`) and MSCG (`ctrl 4`, init mask `0x000a_44a3`, active mask `0x000a_04a3`) during RM state load, pairing `PERF` state notifications (`0x13/0x0a`, `0xd4` B) with `PG_CTRL_ALLOW`/`DISALLOW` transitions (`0x03/0x04`, `0x03/0x05`).
- **nvdriver:** `gp10x_lpwr` lands the stock 580.178.04 GP102 P40 LPWR/PG/PERF RPC wire builders, `PG_CTRL_INIT` `statsDmemOffset` parser, and `LpwrGateController` as a standalone `no_std` core module without runtime wiring yet. `LpwrGateController` explicitly defers P8 idle entry and `PG_CTRL_ALLOW` until after GR/FECS/GPCCS, golden image, BLCG/SLCG, CE, events, and MCLK SEQ1 bring-up complete (`mark_gr_ready`), disallows active controllers before any MCLK P0 switch, P0 raise, or teardown, and latches fail-closed on LPWR init failure.
- **Why:** On live Tesla P40 silicon, issuing P8 idle / `PG_CTRL_ALLOW` during early PMU session start (before GR and MCLK SEQ1 initialization completed) caused bring-up failure, whereas deferring to the first post-GR idle tick restored clean wake/sleep and 0-Xid operation. Landing the pure wire builders and ordering state machine standalone allows independent verification ahead of Pascal PMU runtime wiring.
- **Stock's likely reason:** stock coordinates LPWR/PG registration across the full RM OBJLPWR/OBJGR/OBJPERF state-load graph so `PG_CTRL_ALLOW` never executes before GR and memory-clock engines are ready.
- **Suspect it when:** runtime PMU integration attempts to arm LPWR before GR bring-up finishes, or when comparing empty-card idle power before runtime wiring and MSCG residency work are complete.
- **Code:** `src/nvidia/src/gpu/gp10x_lpwr.rs` (`LpwrGateController`, `build_lpwr_*`, `build_pg_ctrl_*`, `write_perf_state_notify_rpc`).
- **Status:** open (standalone core module; runtime wiring follows Pascal PMU upstreaming).

### SD-5263: `0x2080a0b1` disables info serialization for VFE variable kinds `0x0a`/`0x0c` and caps aggregate `BIT 'V'` VFIELD cache at 32 descriptors

- **Stock (with source):** In 580.178.04 (`nv-kernel.o_binary` `_nv058548rm` -> `_nv060260rm` -> `_nv017946rm` -> `_nv016534rm` -> `_nv000270rm` [D]), `NV2080_CTRL_CMD_PERF_VFE_VARS_GET_INFO` (`0x2080a0b1`) serializes VFE variable kinds `0x0a` (`_nv016485rm`, requiring entry extra bytes `>= 0x19`) and `0x0c` (`_nv016488rm`, using chip-specific `0x1e00`/`0x9600` defaults) and allocates per-object `BIT 'V'` VFIELD descriptor blocks dynamically for referenced fuse IDs `0..=0x37` (up to 3 descriptors per ID, no fixed 32-entry aggregate limit).
- **nvdriver:** `tesla_vfe_vars` sets `info_ok = false` (leaving `vfe_vars_read` intact for `0x2080a0b3`, while causing `0x2080a0b1` to return `INVALID_STATE`) when a board's VFE Table 3.0 contains kind `0x0a` or `0x0c`, and `tesla_vfe_vfields` caches at most `MAX_VFE_VFIELDS = 32` total descriptor slots across all referenced fuse IDs (setting `info_ok = false` via `VbiosError::Bounds` if more than 32 descriptors are referenced).
- **Why:** Keep `0x2080a0b1` fail-closed rather than emitting incomplete/mis-serialized `0x0a`/`0x0c` payloads, and keep `VbiosTeslaClocks` fixed-size and compact in kernel/no-alloc paths without inflating stack or static struct footprint for tables that exceed 32 aggregate VFIELD descriptors.
- **Stock's likely reason:** stock parses VFE variables into heap-allocated `BOARDOBJ` instances in full RM and supports chip-specific subclasses across the entire Maxwell–Blackwell table set.
- **Suspect it when:** a Pascal/Maxwell board whose VBIOS includes VFE variable kind `0x0a`/`0x0c` or references more than 32 total `BIT 'V'` VFIELD descriptors across 11+ multi-descriptor fuse IDs returns `NV_ERR_INVALID_STATE` (`0x40`) from `0x2080a0b1`.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`tesla_vfe_vars`, `tesla_vfe_vfields`, comments `Stock divergence SD-5263`).
- **Status:** open (Tesla P4/P40 VBIOS tables have neither kind `0x0a`/`0x0c` nor >32 VFIELD descriptors; add `_nv016485rm`/`_nv016488rm` or dynamic/larger storage if a board needs them).

### SD-5239: `0x2080b201` (`VOLT_RAILS_GET_INFO`) leaves rail device fields at `0xff`/`0` on GV100 when `VbiosVoltDevices` is unpublished

- **Stock:** 580.178.04 `_nv058654rm` populates each rail's `voltDevIdxDefault`, `voltDevIdxIpcVmin`, and `voltDevMask` fields from the live VOLT device table alongside the Voltage Rail Table 1.0 payload.
- **nvdriver:** `volt_rails_get_info_with_summary` reads `gpu.vbios_volt_devices` when present, but GV100 runtime activation currently publishes `VbiosVoltRails` without `VbiosVoltDevices`, so `0x2080b201` returns `NV_OK` with `dev_default`/`dev_ipc_vmin` set to `0xff` and `voltDevMask` set to `0` on that path.
- **Why:** Keeps PR `#5239` scoped to the `0x2080b201` Voltage Rail Table 1.0 decoder and handler without widening GV100 runtime device-table publication behavior.
- **Stock's likely reason:** Guess: stock initializes both VOLT rail and device board-object groups together during `OBJVOLT` state init before serving `0x2080b201`.
- **Suspect it when:** A GV100 client inspects `voltDevIdxDefault`, `voltDevIdxIpcVmin`, or `voltDevMask` from `0x2080b201` and sees `0xff`/`0` while the rail table itself is populated.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`volt_rails_get_info_with_summary` caller, comment `stock divergence SD-5239`).
- **Status:** open.

### SD-5239b: `try_read_prom_vbios_volt_rails_into` rejects Voltage Rail Table 1.0 entries longer than 14 bytes

- **Stock:** The 580.178.04 Voltage Rail Table 1.0 parser clamps `entry_size > 14` to 14 bytes and continues decoding.
- **nvdriver:** `try_read_prom_vbios_volt_rails_into` checks `!(7..=14).contains(&es)` and returns `false` (resetting `out`), so `0x2080b201` returns `NV_ERR_NOT_SUPPORTED` for tables with `entry_size > 14`.
- **Why:** Fail closed on unmodelled entry formats until layouts longer than 14 bytes are modelled and verified.
- **Stock's likely reason:** Guess: newer VBIOS revisions append trailing fields while keeping the first 14 bytes compatible with Voltage Rail Table 1.0 decoders.
- **Suspect it when:** A board whose Voltage Rail Table 1.0 has `entry_size > 14` fails `0x2080b201` with `NV_ERR_NOT_SUPPORTED`.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`try_read_prom_vbios_volt_rails_into`, comment `stock divergence SD-5239b`).
- **Status:** open.

### SD-5239c: `try_read_prom_vbios_volt_rails_into` rejects Voltage Rail Table 1.0 entries with a non-`0xff` byte at offset `+12`

- **Stock:** In `_nv060774rm`, a non-`0xff` byte at entry offset `+12` invokes `_nv000354rm` and continues decoding.
- **nvdriver:** `try_read_prom_vbios_volt_rails_into` checks `if es >= 13 && raw_tail[8] != 0xff` and returns `false` (resetting `out`), so `0x2080b201` returns `NV_ERR_NOT_SUPPORTED` for tables that populate byte `+12`.
- **Why:** Fail closed until `_nv000354rm` and the byte-`+12` field behavior are modelled and verified.
- **Stock's likely reason:** Guess: byte `+12` references an optional entry used only by some boards.
- **Suspect it when:** A board whose Voltage Rail Table 1.0 entry has a non-`0xff` byte at offset `+12` fails `0x2080b201` with `NV_ERR_NOT_SUPPORTED`.
- **Code:** `src/nvidia/src/rmapi/nvml_ctrl.rs` (`try_read_prom_vbios_volt_rails_into`, comment `stock divergence SD-5239c`).
- **Status:** open.

### SD-5255: GP104 defers `PFIFO | PGRAPH` IRQ arm until after `gp104_pmu_i2c::Session::start`

- **Stock:** Unknown/unverified in disassembly here — stock 580.178.04's activation-time interrupt enable behavior and its `OBJMC` / `OBJGR` interrupt enable ordering relative to PMU/GR state load have not been cited from a stock source for this entry.
- **nvdriver:** For `ChipId::Gp104` when `gp104_runtime_fw` is loaded (`defer_gp104_irq_arm`), `boot_maxwell_pascal_pre_gsp_inner` passes `defer_irq_arm = true` into `activate_legacy_runtime`, postponing `arm_legacy_pgraph_irq` until after `gp104_pmu_i2c::Session::start` finishes. Arming is skipped and recorded with `NOTE_PGRAPH_ARM_SKIPPED` (`0x4952_0008`) when: (1) `pci` is null (returns silently before any note/lock), (2) `Session::start` returned `StartError::Unresolved` (`PGRAPH_ARM_SKIP_SESSION_ERR = 4`), (3) `NV_PMC_ENABLE` cannot be read, returns an unreadable sentinel, or has `NV_PMC_ENABLE_PGRAPH` clear after `Session::start` succeeded, failed with `StartError::Clean`, or did not run (`PGRAPH_ARM_SKIP_PGRAPH_GATED = 5`), or (4) node/GPU ID/engine lookup fails (`PGRAPH_ARM_SKIP_NO_NODE = 1`, `PGRAPH_ARM_SKIP_NO_GPU_ID = 2`, `PGRAPH_ARM_SKIP_NO_ENGINE = 3`).
- **Why:** On cold-FLR GP104 (Tesla P4), PGRAPH/FECS remain gated in `NV_PMC_ENABLE` until `gp104_pmu_i2c::Session::start` completes; arming earlier reads PRI-faulting `PGRAPH_INTR` and causes repeated `NOTE_IRQ_STORM (-5)` retries.
- **Stock's likely reason:** Guess: stock enables interrupts once engine state load and PGRAPH ungating are orchestrated in its unified `gpuStateLoad` sequence, whereas nvdriver runs `activate_legacy_runtime` before `gp104_pmu_i2c::Session::start`.
- **Suspect it when:** First open on GP104 logs repeated `NOTE_IRQ_STORM (-5)` retries while PGRAPH/FECS is gated, or emits `NOTE_PGRAPH_ARM_SKIPPED` (`0x4952_0008`) leaving `PFIFO | PGRAPH` IRQs unarmed.
- **Code:** `src/nvidia/kernel/adapter_start.rs` (`boot_maxwell_pascal_pre_gsp_inner`, comment `stock divergence SD-5255`), `src/nvidia/kernel/rmapi_node.rs` (`arm_legacy_pgraph_irq`, `NOTE_PGRAPH_ARM_SKIPPED`), `src/nvidia/kernel/rmapi_engine.rs` (`activate_legacy_inner`, `activate_legacy_with_irq_arm`).
- **Status:** open.

## SR-IOV and vGPU mediation

### SD-5295: `vf_answer_license_control` reports `LICENSED` (`2`) and `OK` for `0x2081_0109` on mediated VFs

- **Stock:** In 580.178.04 `_nv017853rm` (`src/nvidia/src/rmapi/control_table.rs:1983`, `src/nvidia/src/rmapi/ctrl_ext8.rs:495-503`, verified in `tools/mock_gv100_diff.py:1963-1964`), `0x2081_0109` (176-byte parameter block) clears `params[168] = 0` and returns `NV_ERR_NOT_SUPPORTED` (`0x56`).
- **nvdriver:** When the underlying handler returns `OK` or `NOT_SUPPORTED` for `0x2081_0109` with a `>= 176`-byte parameter block, `vf_answer_license_control` zeros the buffer on `NOT_SUPPORTED`, writes `VF_LICENSE_STATE_LICENSED` (`2`) at offset `0`, and returns `NvStatus::OK`.
- **Why:** Mediated VF guest drivers on unlicensed/consumer GPUs require a licensed state response to proceed with mediated VF bring-up rather than stopping on `NOT_SUPPORTED` or an unlicensed status.
- **Stock's likely reason:** Guess: stock leaves `0x2081_0109` unsupported in the bare-metal handler and gates vGPU guest capabilities on licensed vGPU deployments.
- **Suspect it when:** A mediated VF guest inspects fields beyond offset `0` of the `0x2081_0109` reply or expects `NV_ERR_NOT_SUPPORTED` / `params[168] = 0`.
- **Code:** `src/nvidia/kernel/gsp_bringup/vf_session.rs` (`vf_answer_license_control`, comment `stock divergence SD-5295`).
- **Status:** open.

### SD-5295b: `vf_answer_license_control` sets `params[0] = 1` on `OK` `0x2081_0108` replies when `params[0] == 0`

- **Stock:** In 580.178.04 `_nv017850rm -> _nv029325rm` (`src/nvidia/src/rmapi/control_table.rs:1982`, `src/nvidia/src/rmapi/gpu.rs:21960`, `analysis/closed-driver-580/rmapi-implementation-notes.md:436`), `0x2081_0108` (`CMD_BINARY_API_108` / `LICENSE_QUERY`) clears the flag byte (`params[0] = 0`), entry count (`+0x84`), and trailing byte (`+0x3d8`) and returns `NV_OK` when no license entries are present.
- **nvdriver:** When `0x2081_0108` succeeds (`NvStatus::OK`) with a non-empty parameter buffer and `params[0] == 0`, `vf_answer_license_control` rewrites `params[0] = 1` before returning `NvStatus::OK`.
- **Why:** Mediated VF guest drivers on unlicensed/consumer GPUs expect the license-query flag byte to report active/licensed status alongside `0x2081_0109` (`SD-5295`) during bring-up.
- **Stock's likely reason:** Guess: stock leaves `params[0] = 0` on unlicensed/bare-metal boards where no vGPU license record is loaded.
- **Suspect it when:** A mediated VF guest inspects `params[0]` from `0x2081_0108` expecting `0` (unlicensed) or reads accompanying license table entries inconsistent with `params[0] == 1`.
- **Code:** `src/nvidia/kernel/gsp_bringup/vf_session.rs` (`vf_answer_license_control`, comment `stock divergence SD-5295b`).
- **Status:** open.

### SD-5452: Forced full-PDB (`PDB 0`) VF TLB invalidation while a page-directory hold is active

- **Stock:** In 580.178.04 (`kgmmuCommitTlbInvalidate_TU102` / `NV_PFB_PRI_MMU_INVALIDATE` `ALL_PDB` bit 1, mirrored in `src/nvidia/src/gpu/ga10x_gsp.rs` and `VfVmmuSlot::invalidate_pdb` in `src/nvidia/kernel/gsp_bringup/vf_session.rs`), a TLB invalidation targets the requested page-directory base (`PDB`) unless `ALL_PDB` is set or `PDB == 0`.
- **nvdriver:** While `VfVmmuSlot::page_directory_hold` is active, `effective_invalidate_pdb()` promotes any valid guest PDB invalidation request to `PDB 0` (invalidate all PDBs) rather than invalidating only the guest-requested PDB.
- **Why:** When an ambiguous or pending page-directory control holds the VF's page-directory state, promoting to `PDB 0` ensures no translation cached under the held directory can survive a guest TLB invalidation.
- **Stock's likely reason:** Guess: stock vGPU hosts handle page-directory controls synchronously inside the vGPU plugin and do not maintain an asynchronous `page_directory_hold` state in the PF mediator.
- **Suspect it when:** A VF with an active page-directory hold experiences broader-than-requested TLB invalidations (extra TLB misses) during guest page-table updates.
- **Code:** `src/nvidia/kernel/gsp_bringup/vf_session.rs` (`effective_invalidate_pdb`, comment `stock divergence SD-5452`).
- **Status:** open (intentional safety invariant while `page_directory_hold` is active).

### SD-5325: `gp106_acr::prepare` fails closed on PRI-fault or bus-loss words in debug-fuse reads

- **Stock:** In 580.178.04 GP106 ACR image preparation (`gp106_acr::prepare`, reading `hs::REG_10AC08` bit 20 to select the image and again to select its signature), the BAR0 fuse readbacks are consumed as read without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** Both `hs::REG_10AC08` reads go through `bar0_poll::read32_checked` and return `hs::Error::Provider(INVALID_STATE)` (`0x40`) on PRI-fault or bus-loss readbacks before any prepared image can escape.
- **Why:** A PRI fault or bus loss must fail closed rather than treating bit 20 of a fault word (e.g., `0xffff_ffff` or `0xbadf_xxxx`) as a live debug-fuse assertion and selecting the debug image or signature.
- **Stock's likely reason:** Guess: stock assumes the BAR0 register aperture is healthy during ACR image preparation and treats fuse reads as plain scalar words.
- **Suspect it when:** `gp106_acr::prepare` returns `hs::Error::Provider(NV_ERR_INVALID_STATE)` (`0x40`) while reading `hs::REG_10AC08`.
- **Code:** `src/nvidia/src/gpu/gp106_acr.rs` (`prepare`, comment `stock divergence SD-5325`).
- **Status:** open.

## GSP-RM falcon requests (GMCAPI)

### SD-1818: a failed falcon request of GSP-RM stops the transport at once

- **Stock:** 620.85.02 `_kgspRpcDrainOneEvent` (`kernel_gsp.c:2116`) prints `GMCAPI event 0x%08x failed` and returns
  `NV_OK`, so RPCs are still sent. If GSP-RM stays suspended for the request, they time out, and at the latest the third
  timeout (`RmGspRpcTimeoutGpuResetThreshold`, `kernel_gsp.c:3888`, `:4075`) sets `bFatalError`.
- **nvdriver:** the first failed or refused falcon request (`EXEC_GENERIC_BOOTLOADER`, `EXEC_HS_BINARY`) stops the
  transport: every later RPC fails with `ENODEV` until the GPU is booted again, and a sleep does not save GSP-RM.
- **Why:** GSP-RM may still be suspended for the request. Each RPC would then wait for its whole deadline under the RM
  lock, and the mailbox bit that says "suspended for a sleep" would be ambiguous.
- **Stock's likely reason:** guess: a request can fail without leaving GSP-RM suspended, and the timeout count already
  ends the other case.
- **Suspect it when:** the log has `GSP-RM transport stopped after a failed falcon request` and every RM call that
  needs GSP-RM fails from there on, where stock logs one failed event and keeps working. Calls the kernel side answers
  itself, such as `GPU_GET_ID` on an existing subdevice, still succeed.
- **Code:** `src/nvidia/kernel/ga10x_gsp.rs` (`failed_falcon_request`).
- **Status:** open.

### SD-1818b: a context buffer in register memory cannot be mapped by UVM

- **Stock:** 620.73.04 `nvGpuOpsGetChannelResourcePtes` (`nv_gpu_ops.c:11176-11179`) accepts `ADDR_REGMEM` besides system
  and video memory. 580.178.04 and 615.71.09 refuse it with `NV_ERR_NOT_SUPPORTED`.
- **nvdriver:** `get_channel_resource_ptes` refuses it for every release.
- **Why:** nothing here hands out such a buffer, and the open sources do not show which GPU has one.
- **Stock's likely reason:** 620 counts a "GTA work queue" among the context buffers (comment at `nv_gpu_ops.c:361`).
- **Suspect it when:** registering a channel with UVM fails with `NV_ERR_NOT_SUPPORTED` on a GPU newer than Blackwell.
- **Code:** `src/nvidia/src/uvm/channel.rs` (`get_channel_resource_ptes`, stock divergence SD-1818b).
- **Status:** open.

## NVDEC, SEC2, and Falcon

### SD-5318: `start_ls_falcon_outcome` reads `FALCON_DMACTL` before clearing `IRQMCLR`/`MAILBOX0` and classifies PRI/bus-loss reads

- **Stock:** Unknown/unverified in disassembly here — stock 580.178.04's exact `FALCON_DMACTL` read position relative to `FALCON_IRQMCLR`/`FALCON_MAILBOX0` clears has not been cited from a stock binary source for this entry. Prior `nvdriver` code in `start_ls_falcon_for_arch` wrote `FALCON_IRQMCLR` and `FALCON_MAILBOX0` before reading `FALCON_DMACTL`, and did not check `SCTL`, `DMACTL`, `CPUCTL`, `IDLESTATE`, or halted `MAILBOX0` for PRI-error or bus-loss words.
- **nvdriver:** `start_ls_falcon_outcome` reads and classifies `FALCON_DMACTL` via `read32_classify` **before** writing `FALCON_IRQMCLR` or `FALCON_MAILBOX0`. A bus-loss word (`0xffff_ffff`) fails closed immediately with `INVALID_STATE` (`0x40`) and zero register writes; an engine-local PRI error (`0xbad0_0000..=0xbadf_ffff`) returns `PreStartPriError` (skipped in batch boot, `INVALID_STATE` in single-engine start). On the halted branch, bus-loss on `MAILBOX0` also fails closed with `INVALID_STATE` while PRI-pattern firmware error codes stay `NotReady`.
- **Why:** Prevents writing a corrupted `DMACTL` value back, mutating `IRQMCLR`/`MAILBOX0`, or starting the Falcon CPU when the engine is gated, faulted, or off the bus.
- **Stock's likely reason:** Guess: stock assumes the target Falcon aperture is accessible and un-gated before issuing LS boot register writes.
- **Suspect it when:** `start_ls_falcon_for_arch` or `boot_video_engines_for_arch` returns `NV_ERR_INVALID_STATE` (`0x40`) or skips an engine without issuing `IRQMCLR`/`MAILBOX0` writes on a board where `DMACTL` returns a PRI-error or bus-loss word.
- **Code:** `src/nvidia/src/gpu/video_falcon.rs` (`read32_classify`, `probe_ls_authenticated_for_arch`, `start_ls_falcon_outcome`, comment `SD-5318`).
- **Status:** open.

### SD-5357: `gp106_sec2_run::prepare_mc` fails closed on PRI-fault or bus-loss words in the else-branch `0x20c` diagnostic read

- **Stock:** In 580.178.04 GP106 MC+1a8 `_nv043589rm` (called via MC+198 `_nv043581rm`, reproduced in `src/nvidia/src/gpu/gp106_sec2_run.rs`), the `else` branch performs a void diagnostic read of `0x20c` whose value is discarded; an unexpected `0x20c` word does not abort `prepare_mc`.
- **nvdriver:** `prepare_mc` reads `0x20c` in the `else` branch through `bar0_poll::read32_checked`, failing closed immediately with `INVALID_STATE` (`0x40`) on NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) readbacks. Any other (valid) unexpected `0x20c` value is still ignored and does not abort `prepare_mc`. (The other three BAR0 reads in `gp106_sec2_run`—`0x80` branch decision, `0x20c` RMW input, and `boot::BASE + 4` saved IRQ mask—also use `bar0_poll::read32_checked`.)
- **Why:** On a lost PCIe link (`0xffff_ffff`) or PRI error (`0xbad0_0000..=0xbadf_ffff`), proceeding past `prepare_mc` runs subsequent SEC2 reset/launch steps against a dead or faulting BAR0 aperture instead of failing closed before issuing writes.
- **Stock's likely reason:** Guess: stock assumes the BAR0 aperture is healthy during the void MC operation and relies on higher-level surprise-removal / Xid handling for bus loss.
- **Suspect it when:** `gp106_sec2_run::run` returns `Error::Service(NV_ERR_INVALID_STATE)` (`0x40`) from the `prepare_mc` `else`-branch `0x20c` read before any SEC2 reset writes are issued.
- **Code:** `src/nvidia/src/gpu/gp106_sec2_run.rs` (`prepare_mc`, comment `stock divergence SD-5357`).
- **Status:** open.

## GP106 SEC2 TLB invalidation and FB flush PRI-fault rejection

### SD-5341: `gp106_sec2_tlb` rejects PRI fault words and bus loss on `0x100c80` and `0x70000`

- **Stock:** In 580.178.04 `_nv034591rm` / `_nv040843rm` (TLB invalidate Space/Ack polling on `NV_PFB_PRI_MMU_CTRL` `0x100c80`) and `_nv018613rm` (`NV_UFLUSH_FB_FLUSH` `0x70000` poll and post-timeout diagnostic reads, reproduced in `src/nvidia/src/gpu/gp106_sec2_tlb.rs` and verified by `tools/gp106/check.sh tlb`), raw register words are masked directly (`& 0xff0000`, `& 0x8000`, `& 3`) without checking for NVIDIA PRI error words (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus loss (`0xffff_ffff`).
- **nvdriver:** `gp106_sec2_tlb::wait` and `gp106_sec2_tlb::framebuffer_flush` read `0x100c80` and `0x70000` through `bar0_poll::read32_checked`, failing closed immediately with `Error::Service(INVALID_STATE)` on any PRI fault word or `0xffff_ffff` bus-loss readback while preserving exact event ordering for all valid register words.
- **Why:** On a lost PCIe link (`0xffff_ffff`) or PRI error (`0xbadf_5000`, `0xbadf_8000`), raw bit masks falsely satisfy Space (`& 0xff0000 != 0`), Ack (`& 0x8000 != 0`), or flush-idle (`& 3 == 0`) checks and report TLB invalidation / FB flush success against a dead or faulting GPU.
- **Stock's likely reason:** Guess: stock assumes higher-level surprise-removal / Xid paths catch bus loss separately and keeps the tight MMU/UFLUSH poll loops to simple bit masks.
- **Suspect it when:** A GP106 SEC2 TLB invalidate or FB flush unexpectedly returns `INVALID_STATE` when hardware legitimately returns a word in `0xbad0_0000..=0xbadf_ffff` or `0xffff_ffff` (not possible for valid `0x100c80` / `0x70000` status encodings).
- **Code:** `src/nvidia/src/gpu/gp106_sec2_tlb.rs` (`wait`, `framebuffer_flush`, comment `stock divergence SD-5341`).
- **Status:** open.

### SD-5326: `nvdec_hs_run` fails closed on PRI-fault or bus-loss words in control, VPR, fuse, and `PMC_ENABLE` reads

- **Stock:** In 580.178.04 `nvdec_hs_run` (`vpr_index`, MemorySystem+ca8/+cb0 `_nv045506rm`/`_nv045392rm` `range_8be0`, `_nv043619rm` `mc_reset` and `reset_phase_with`, `_nv028445rm` `direct_load`, MemorySystem+dc8 `_nv044493rm`, `_nv018167rm`, and `_nv016965rm` in `run`), BAR0 reads of `VPR_INDEX`, `REG_1180FC`, `REG_1180F4`, `PMC_ENABLE`, `BASE2_24`, `REG_21644`, and `REG_10AC08` are consumed as read without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** Those reads go through `bar0_poll::read32_checked` and fail closed with `Error::Provider(INVALID_STATE)` (`0x40`) when a PRI-fault or bus-loss word is returned. Because `reset_phase_with` is shared, its `PMC_ENABLE` check also applies to the SEC2 callers in `acr_load.rs` and `falcon_ls_start.rs`.
- **Why:** A PRI fault or bus loss must abort the scrub predicate, HS launch, or Falcon reset rather than selecting a debug fuse/bundle, miscomputing the VPR range, or writing a faulted word back into `PMC_ENABLE` or `BASE2_24`.
- **Stock's likely reason:** Guess: stock assumes the BAR0 register aperture is healthy during NVDEC/SEC2 bring-up and treats these registers as plain scalar words.
- **Suspect it when:** `scrub_predicate`, `direct_load`, `run`, `mc_reset`, or `reset_phase_with` (including SEC2 callers in `acr_load.rs` and `falcon_ls_start.rs`) returns `Error::Provider(NV_ERR_INVALID_STATE)` (`0x40`).
- **Code:** `src/nvidia/src/gpu/nvdec_hs_run.rs` (`vpr_index`, `range_8be0`, `mc_reset`, `reset_phase_with`, `direct_load`, `run`, comment `stock divergence SD-5326`); shared `reset_phase_with` callers in `src/nvidia/src/gpu/acr_load.rs` and `src/nvidia/src/gpu/falcon_ls_start.rs`.
- **Status:** open.

## ACR load

### SD-5331: `acr_load` fails closed on PRI-fault or bus-loss words in debug-fuse, HWCFG, and `mc_gate` reads

- **Stock:** In 580.178.04 `acr_load` (`write_region_image`, `prepare_image`, and `OBJMC+198` `_nv043581rm` `mc_gate`), BAR0 reads of `flcn::REG_10AC08`, the HWCFG comparison register in `write_region_image`, `PMC_DEVICE`, and `PMC_20C` are consumed as read without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** Those non-diagnostic reads go through `bar0_poll::read32_checked` and return `Error::Provider(INVALID_STATE)` (`0x40`) on PRI-fault or bus-loss readbacks. On `mc_gate` failure (before any Falcon reset or DMA publish), `acr_load::launch` and `acr_unload::unlock` release the already-allocated image (ignoring a secondary release error so the original read error is preserved).
- **Why:** A PRI fault or bus loss must fail closed rather than selecting a debug image/signature, falsely reporting `Changed`/matching HWCFG bytes, or writing a fault word back into `PMC_20C`.
- **Stock's likely reason:** Guess: stock assumes the BAR0 register aperture is healthy during ACR load/unload and treats fuse/PMC reads as plain scalar words.
- **Suspect it when:** `acr_load::write_region_image`, `acr_load::prepare_image`, `acr_load::mc_gate`, `acr_load::run_hs`, or `acr_unload::unlock` returns `Error::Provider(NV_ERR_INVALID_STATE)` (`0x40`) while reading `REG_10AC08`, the region HWCFG register, `PMC_DEVICE`, or `PMC_20C`.
- **Code:** `src/nvidia/src/gpu/acr_load.rs` (`write_region_image`, `prepare_image`, `mc_gate`, `launch`, comment `stock divergence SD-5331`), `src/nvidia/src/gpu/acr_unload.rs` (`launch_inner`, `unlock`).
- **Status:** open.

### SD-5386: `gp106_acr_verify::check_mailbox` fails closed with `INVALID_STATE` on PRI-fault or bus-loss mailbox reads (and skips `MAILBOX1` when `MAILBOX0` faults)

- **Stock:** In 580.178.04 `_nv016730rm` (`OBJACR+0x158`) and `_nv016938rm` (`OBJACR+0x1a0`), `MAILBOX0` (`0x87040`) and `MAILBOX1` (`0x87044`) are read unconditionally in order without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words, and any nonzero `MAILBOX0` returns `NV_ERR_GENERIC` (`0xffff`).
- **nvdriver:** `check_mailbox` reads `MAILBOX0`, `MAILBOX1`, and the `0xb` secondary `MAILBOX1` read through `bar0_poll::read32_checked`, returning `Err(INVALID_STATE)` (`0x40`) on PRI-fault or bus-loss words. When `MAILBOX0 == 0` and `MAILBOX1` faults, this rejects a readback that previously returned `Ok((NvStatus::OK, _))`; when `MAILBOX0` itself faults (returning early before issuing the `MAILBOX1` read) or when `MAILBOX0 != 0` and `MAILBOX1` (or the `0xb` secondary `MAILBOX1` read) faults, it returns `Err(INVALID_STATE)` instead of `Ok((GENERIC, _))`.
- **Why:** On a PRI fault or lost PCIe link, treating a fault word as an ordinary mailbox payload would either falsely report success (`OK` when `MAILBOX0 == 0` and `MAILBOX1` faults) or misreport transport/bus failure as `NV_ERR_GENERIC` (`0xffff`), and would issue further register reads against a faulted or absent SEC2 aperture.
- **Stock's likely reason:** Guess: stock assumes the SEC2 BAR0 aperture is accessible after ACR execution and maps all nonzero `MAILBOX0` values to `NV_ERR_GENERIC`.
- **Suspect it when:** `gp106_acr_verify::check_mailbox` returns `Err(NV_ERR_INVALID_STATE)` (`0x40`) instead of `Ok((OK, _))` (when `MAILBOX0 == 0` and `MAILBOX1` faults) or `Ok((0xffff, _))` (when `MAILBOX0` faults or when `MAILBOX0 != 0` and `MAILBOX1` / secondary `MAILBOX1` faults), or does not issue the `MAILBOX1` read after a faulted `MAILBOX0`.
- **Code:** `src/nvidia/src/gpu/gp106_acr_verify.rs` (`check_mailbox`, comment `stock divergence SD-5386`).
- **Status:** open.

### SD-5385: `acr_wpr_region::data` fails closed on PRI-fault or bus-loss words before shifting right

- **Stock:** In 580.178.04 `OBJACR+150` (`_nv016745rm`), the indexed readback from `INDEXED_REGISTER` (`0x100cd4`) is shifted right by 4 unconditionally without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** `acr_wpr_region::data` routes the `0x100cd4` read through `bar0_poll::read32_checked`, returning `Err(INVALID_STATE)` (`0x40`) immediately on PRI-fault or bus-loss readbacks without shifting or issuing subsequent index writes/reads.
- **Why:** Shifting a fault word right by 4 discards the `0xbad*` / `0xffff` error prefix and fabricates a bogus WPR address or access nibble.
- **Stock's likely reason:** Guess: stock assumes the BAR0 register aperture is healthy when querying WPR bounds and treats the indexed readback as a plain scalar word.
- **Suspect it when:** `acr_wpr_region::read_region` returns `Err(NV_ERR_INVALID_STATE)` (`0x40`) on a read of `0x100cd4`, or when comparing against the stock `OBJACR+150` oracle rows containing `0xffffffff`.
- **Code:** `src/nvidia/src/gpu/acr_wpr_region.rs` (`data`, comment `stock divergence SD-5385`).
- **Status:** open.

## Kepler GK104 offline PFIFO / RAMFC helpers

### SD-5358: `gk104_fifo::translate_ramfc_write` clears only `0xac` bit 17, omits `nouveau`'s extra `0xb8` write, and forces `0xe4` unprivileged

- **Stock:** Unverified in full for all GK104 channel types here. The existing 470.256.02-derived offline builder in `src/nvidia/src/fifo/kepler_ramfc.rs` (tested on GK107 copy-engine channels) does not store `0xac` or `0xb8` (leaving both `0`), whereas MIT-licensed `nouveau` (`nvkm/engine/fifo/gk104.c`) writes `0xac = 0x1f` and `0xb8 = 0xf800_0000`. At offset `0xe4`, both `nouveau` and `kepler_ramfc.rs` encode `0x20` (`privileged << 5`) for privileged channels and `0` for unprivileged channels.
- **nvdriver:** `gk104_fifo::translate_ramfc_write` (offline and uncalled today):
  - At `0xac`: clears only bit 17 (`val & !0x0002_0000`, Volta's `0x20000` bit) and preserves all other bits instead of writing `nouveau`'s `0x1f` (unverified departure from `nouveau` for general GK104 channels until closed-driver REA covers them). This matches the zero left by the `kepler_ramfc` builder only when the input has no other bits set.
  - At `0x94`: emits `extra: Some((0x9c, 0x0000_0100))` and omits `nouveau`'s `0xb8 = 0xf800_0000` write (unverified departure from `nouveau` for general GK104 channels until closed-driver REA covers them).
  - At `0xe4`: **intentional privilege policy** — always forces `0` (unprivileged) rather than propagating `0x20`, so root-launched user CUDA channels never receive hardware privilege. This policy choice is deliberate and does not depend on further REA.
- **Why:** Avoids carrying `nouveau`-only `0xac`/`0xb8` writes that conflict with `fifo::kepler_ramfc`'s current 470-derived builder, and enforces least-privilege channel setup at `0xe4`.
- **Stock's likely reason:** Guess: `nouveau` initializes `0xac` and `0xb8` for its channel engine setup, and stock `470.256.02` sets `0xe4 = 0x20` only for privileged kernel channels (`kepler_ramfc.rs` models the `privileged` bit as a boolean without establishing a kernel-only restriction).
- **Suspect it when:** A GK104 graphics/compute channel faults or mis-schedules after `translate_ramfc_write` is wired in and expects non-zero RAMFC `0xac` or `0xb8`, or when a kernel-internal privileged channel genuinely requires `0xe4 = 0x20`.
- **Code:** `src/nvidia/src/gpu/gk104_fifo.rs` (`translate_ramfc_write`, comment `stock divergence SD-5358`).
- **Status:** open.

### SD-5334: `gp106_sec2_control` fails closed on PCIe bus loss and enabled-state PRI errors, and skips faulted disabled-SEC2 writes

- **Stock:** In 580.178.04 GP106 SEC2 reset, context binding, and halt polling (`_nv028759rm`, `_nv028467rm`, `_nv055862rm`, `_nv028785rm`, `_nv028782rm`), BAR0 control reads are consumed directly without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** Non-diagnostic control, RMW, poll, and `HWCFG1` reads in `bind_wait`, `bind`, `reset`, and `wait_halt` use `bar0_poll::read32_checked`, and `pulse`/`scrub` route `BASE + 0x3c0`, `BASE + 0x40`, and `BASE + 0x10c` through `read_sec2`:
  - PCIe bus loss (`0xffff_ffff`) fails closed with `INVALID_STATE` (`0x40`) unconditionally, including while SEC2 is disabled in `PMC_ENABLE`.
  - While SEC2 is enabled in `PMC_ENABLE`, PRI-error words (`0xbad0_0000..=0xbadf_ffff`) on `BASE + 0x3c0`, `BASE + 0x40`, and `BASE + 0x10c` also fail closed with `INVALID_STATE` (`0x40`).
  - While SEC2 is disabled in `PMC_ENABLE`, PRI-error words return `Ok(None)`: `pulse` skips the `BASE + 0x3c0` RMW instead of fabricating `0` and writing `1`/`0` (except if the deassert read faults after a valid assert write, which fails closed with `INVALID_STATE`), `scrub` skips writing `BASE + 0x40` back, and the `BASE + 0x10c` scrub poll ends.
  - Timeout diagnostic reads, `PMC_ENABLE` flush reads, and healthy register readbacks are unchanged.
- **Why:** A lost GPU (`0xffff_ffff`) must never return `OK` or drive register writes, and a PRI error word must never corrupt `ResetFields`, satisfy `wait_halt`, be written back to `BASE + 0x40`, or fabricate full-word `1`/`0` writes to `BASE + 0x3c0`. Skipping writes on PRI error while SEC2 is held disabled in `PMC_ENABLE` keeps the `[true, false, true]` reset sequence able to proceed on GP10x parts whose disabled engine aperture answers with PRI error words (unverified on GP106 capture here; GV100 trace shows `DMACTL` readable across pulses).
- **Stock's likely reason:** Guess: stock assumes the BAR0 aperture is healthy during SEC2 control sequences and relies on engine-disable ordering rather than per-read fault classification.
- **Suspect it when:** `bind`, `reset`, or `wait_halt` returns `NV_ERR_INVALID_STATE` (`0x40`) on a PRI-error or `0xffff_ffff` readback, or when a disabled-SEC2 reset skips writing `BASE + 0x3c0`/`BASE + 0x40` without returning an error.
- **Code:** `src/nvidia/src/gpu/gp106_sec2_control.rs` (`read_sec2`, `scrub`, `pulse`, `reset`, `bind_wait`, `bind`, `wait_halt`, comment `stock divergence SD-5334`).
- **Status:** open.

### SD-5356: `falcon_ls_start` fails closed on PRI-fault or bus-loss words in control reads

- **Stock:** In 580.178.04 `falcon_ls_start` (`_nv028539rm` `interface_enable`, `_nv055882rm` `Sec2Reset::slot_c8`, `_nv028398rm` `start_with_descriptor`, `_nv028391rm` `bootstrap_os`, and `_nv055947rm` `sec2_unload`), BAR0 reads of `ITFEN` (`+0x48`), `ENGINE_RESET` (`+0x3c0`, both reads), `HWCFG` (`+0x108`), `READY_STATE` (`+0x294`), and `CPUCTL` (`+0x100`) are consumed as read without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** Those six control reads go through `bar0_poll::read32_checked` and fail closed with `Error::Provider(INVALID_STATE)` (`0x40`) when a PRI-fault or bus-loss word is returned (matching `falcon_cpu::start` and `SD-5326`).
- **Why:** A PRI fault or bus loss must abort light-secure Falcon start or unload rather than performing corrupted read-modify-writes on `ITFEN`/`ENGINE_RESET`, computing a bogus DMEM argv offset from `HWCFG`, treating a faulted `READY_STATE` or `CPUCTL` word as ready or halted, or proceeding past a failed reset.
- **Stock's likely reason:** Guess: stock assumes the target Falcon BAR0 aperture is healthy during light-secure start and unload and treats these control registers as plain scalar words.
- **Suspect it when:** `start`, `sec2_unload`, or `falcon_unload` returns `Error::Provider(NV_ERR_INVALID_STATE)` (`0x40`) on a board where one of those control reads returns `0xbad0_0000..=0xbadf_ffff` or `0xffff_ffff`.
- **Code:** `src/nvidia/src/gpu/falcon_ls_start.rs` (`interface_enable`, `Sec2Reset::slot_c8`, `start_with_descriptor`, `bootstrap_os`, `sec2_unload`, comment `stock divergence SD-5356`).
- **Status:** open.

### SD-5366: `gp106_sec2_boot::Loader::load` aborts before IMEM load on PRI-fault or bus-loss `HWCFG` reads

- **Stock:** In 580.178.04 `_nv028470rm` / `_nv028452rm` (GP106 SEC2 HS loader, reading `BASE + 0x108` `HWCFG` before `_nv028523rm` IMEM transfer), the `HWCFG` readback is consumed as a raw word without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words.
- **nvdriver:** `Loader::load` reads `BASE + 0x108` through `bar0_poll::read32_checked`, failing closed with `Error::Register(INVALID_STATE)` (`0x40`) before computing `bootloader_transfer`, loading IMEM, or writing `MAILBOX0`/`BOOTVEC`.
- **Why:** A PRI fault or lost PCIe link in `HWCFG` would otherwise feed a bogus IMEM size field (bits `8:0`) into `bootloader_transfer` and attempt IMEM transfers against a faulted or absent SEC2 aperture.
- **Stock's likely reason:** Guess: stock assumes the SEC2 BAR0 aperture is accessible after reset and treats `HWCFG` as a plain scalar word.
- **Suspect it when:** `gp106_sec2_boot::Loader::load` returns `Error::Register(NV_ERR_INVALID_STATE)` (`0x40`) without loading IMEM when reading `BASE + 0x108`.
- **Code:** `src/nvidia/src/gpu/gp106_sec2_boot.rs` (`Loader::load`, comment `stock divergence SD-5366`).
- **Status:** open.

### SD-5470: GP104 `OBJMSENC` clock-gating loader rejects overflowing table indices and propagates BLCG/SLCG errors

- **Stock:** In 580.178.04 `_nv046424rm` (`OBJMSENC` clock-gating loader on GP104), the table base `(instance + 0x72) << 14` is computed with wrapping 32-bit arithmetic, `_nv030976rm` (BLCG) is called and its return value discarded, and `GPU+0x5c8` (`_nv030977rm`, SLCG) is called next and its return value discarded.
- **nvdriver:** `gp104_nvenc::encode_clock_gating_table` (shared by `EngineRegisters::clock_gating_table` and `load_clock_gating`) rejects any `instance` whose `(instance + 0x72) << 14` would overflow `u32` with `INVALID_ARGUMENT`. `gp104_nvenc::load_clock_gating` still invokes BLCG then SLCG unconditionally (a BLCG failure does not skip SLCG), then returns `blcg.and(slcg)` so any error propagates fail-closed with BLCG's error taking precedence (matching `nvdec_gp104::load_clock_gating`).
- **Why:** An out-of-range instance index must not silently wrap around and alias another engine's clock-gating register table, and a failed BLCG or SLCG register write/feature query must not silently report `OK`. Continuing into SLCG after a BLCG failure preserves stock's call sequence.
- **Stock's likely reason:** Guess: stock only passes valid `OBJMSENC` instance indices (`0`/`1`) from constructed engine objects and treats clock-gating programming as best-effort during engine load.
- **Suspect it when:** `gp104_nvenc::load_clock_gating` returns `NV_ERR_INVALID_ARGUMENT` for an out-of-range instance index or propagates an error from `load_blcg_for`/`load_slcg_for` where stock `_nv046424rm` would have ignored it.
- **Code:** `src/nvidia/src/gpu/gp104_nvenc.rs` (`encode_clock_gating_table`, `EngineRegisters::clock_gating_table`, `load_clock_gating`, comment `stock divergence SD-5470`).
- **Status:** open.

### SD-5361: GP104 video runtime temporarily releases `PMC_ENABLE` with readback verification and persistent reset-rehold tracking for BLCG rollback recovery

- **Stock:** In 580.178.04 `nv-kernel.o_binary` (`_nv046424rm` `0x7c7000`, `_nv046446rm` `0x7c6a90` -> `_nv028772rm` `0x579320` -> `_nv028467rm(false)` `0x577470`, and `_nv046443rm` `0x7c7190`), `_nv046424rm` loads BLCG (`_nv030976rm`) and SLCG (`GPU+0x5c8`, `_nv030977rm`) and returns `NV_OK`, and `_nv046446rm` delegates to Falcon reset (`Falcon+0x90`) and returns `NV_OK`. Stock `OBJMSENC` unload does not call `_nv030310rm` (`clear_blcg`), does not temporarily release `PMC_ENABLE` with a 2 us delay and verified readback/PRI-fault check during failed-load rollback, and does not persist a reset-rehold obligation across unload retries.
- **nvdriver:** `Gp104VideoRuntime::release_reset`, `clear_nvenc_blcg`, `rehold_nvenc_reset`, and `unwind_locked` check `PMC_ENABLE` before clearing latched `OBJMSENC` BLCG. If the encoder is already in reset (`pmc & mask == 0`), recovery writes `pmc | mask`, waits 2 us, verifies a readable non-PRI-fault `PMC_ENABLE` word with `mask` set, clears BLCG via `clock_gating::clear_blcg_for`, and re-asserts reset via `hold_reset`. A per-instance `nvenc_rehold_pending` flag is set whenever recovery enables `PMC_ENABLE` (including on post-write readback error or PRI fault) and stays persisted across unload retries — even when `PMC_ENABLE` reads enabled — until `hold_reset` confirms reset (or no engine remains).
- **Why:** Prevents writing BLCG registers to an encoder in reset (PRI faults), avoids abandoning pending BLCG rollback after a partial load failure whose `hold_reset` already succeeded, and prevents an encoder temporarily enabled solely for BLCG recovery from being left enabled across retries when `clear_blcg_for` and `hold_reset` both fail.
- **Stock's likely reason:** Guess: stock ignores BLCG/SLCG errors on `OBJMSENC` load (`SD-5470`), does not clear `OBJMSENC` BLCG in `_nv046446rm`, and relies on whole-GPU teardown rather than per-engine BLCG rollback recovery.
- **Suspect it when:** A failed GP104 video load leaves `nvenc_cg_loaded` latched while `NVENC` is in reset and a subsequent `state_unload` emits a temporary `PMC_ENABLE` enable write (with 2 us delay and readback), clears BLCG, and re-asserts `PMC_ENABLE` reset (or keeps retrying `hold_reset` on subsequent unloads until confirmed).
- **Code:** `src/nvidia/kernel/gp104_video.rs` (`Gp104VideoRuntime::release_reset`, `Gp104VideoRuntime::clear_nvenc_blcg`, `Gp104VideoRuntime::rehold_nvenc_reset`, `Gp104VideoRuntime::unwind_locked`, comment `stock divergence SD-5361`).
- **Status:** open.

---

## GK104 offline IRQ servicer

### SD-5549: `gk104_irq_service::clear_pgraph_exception_leaves` clears summary latches without per-GPC/TPC/ROP unit status registers

- **Stock:** `nouveau` `v7.0` `drivers/gpu/drm/nouveau/nvkm/engine/gr/gf100.c` (`gf100_gr_trap`) reads and clears per-GPC, per-TPC, and per-ROP/BE HWW status registers alongside the `PGRAPH_EXCEPTION1` (`0x400118`) and `PGRAPH_EXCEPTION2` (`0x40011c`) summary latches so sub-unit traps do not stay latched.
- **nvdriver:** `Gk104IrqServicer::clear_pgraph_exception_leaves` clears hub HWW registers and the `0x400118`/`0x40011c`/`0x400108` summary latches only; per-GPC/TPC/ROP sub-unit registers are not yet read or cleared.
- **Why:** The servicer is currently an offline helper with no runtime callers; topology-aware GPC/TPC/ROP decoding is deferred to a follow-up Phase B slice.
- **Stock's likely reason:** Guess: hardware keeps `PGRAPH_EXCEPTION1`/`2` asserted until every underlying sub-unit trap status bit is cleared.
- **Suspect it when:** Once `gk104_irq_service` is wired at runtime, a shader or GPC/TPC/ROP trap keeps `PGRAPH` asserted across `MAX_SERVICE_PASSES` (8 passes) and `thread_service` masks `PGRAPH` in `NV_PMC_INTR_MSK_0`, silencing later GR and FECS interrupts.
- **Code:** `src/nvidia/src/gpu/gk104_irq_service.rs` (`clear_pgraph_exception_leaves`, comment `stock divergence SD-5549`).
- **Status:** open. Before wiring a runtime caller, clear the unit status registers or disable unhandled GPC/TPC/ROP exception sources.

---

## Non-GPL kernel-open adapters (#5214)

### SD-5223: Non-GPL fallbacks for pre-6.9 primary-GPU detection, bus notifiers, IOMMU domain checks, and Tegra platform driver

- **Stock:** OGKM 580.178.04 (`kernel-open/nvidia/nv.c`, `kernel-open/nvidia/nv-pci.c`, `kernel-open/nvidia/nv-dma.c`) builds with `MODULE_LICENSE("Dual MIT/GPL")` and links against `EXPORT_SYMBOL_GPL` `vga_default_device()`, `bus_register_notifier()`, `iommu_get_domain_for_dev()`, `platform_driver_register()`, `pci_enable_sriov()`, `pcie_reset_flr()`, and `pm_runtime_*`.
- **nvdriver:** Default non-GPL `KBUILD_MODNAME` builds gate those GPL-only hooks behind opt-in macros (`-DNV_RS_GPL_BUS_NOTIFIER=1`, `-DNV_RS_GPL_IOMMU=1`, `-DNV_RS_GPL_PLATFORM=1`, `-DNV_RS_GPL_SRIOV=1`, `-DNV_RS_GPL_FLR=1`, `-DNV_RS_GPL_PM_RUNTIME=1`) and use `nv_rs_pci_is_boot_vga()` (`IORESOURCE_ROM_SHADOW`) on pre-6.9 kernels without `video_is_primary_device()`.
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so these PCI/platform/DMA-retention objects import zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux exports these PCI/IOMMU/platform/PM helpers as `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Suspect it when:** A default non-GPL build does not auto-reclaim retained DMA on physical hot-unplug, does not detect IOMMU domain changes on retained claims, does not register the Tegra194 platform driver (`tegra_gv11b=1`), or misses a pre-6.9 non-x86 arbiter-selected primary display GPU.
- **Code:** `kernel-open/nvidia/pci_adapter.c`, `kernel-open/nvidia/pci_dma_retention.c`, `kernel-open/nvidia/pci_driver.c`, `kernel-open/nvidia/platform_driver.c` (`stock divergence SD-5223`).
- **Status:** open (opt-in via `-DNV_RS_GPL_BUS_NOTIFIER=1`, `-DNV_RS_GPL_IOMMU=1`, `-DNV_RS_GPL_PLATFORM=1`, `-DNV_RS_GPL_SRIOV=1`, `-DNV_RS_GPL_FLR=1`, `-DNV_RS_GPL_PM_RUNTIME=1`).

### SD-5221: Default non-GPL module builds disable kernel hwmon device registration

- **Stock:** 580.178.04 exposes telemetry through RM/NVML (and `nvdriver`'s `hwmon_adapter.c` optionally registers a Linux `hwmon` device via `EXPORT_SYMBOL_GPL` `hwmon_device_register_with_info` and `sysfs_emit`).
- **nvdriver:** Default non-GPL `KBUILD_MODNAME` builds compile `hwmon_adapter.c` against its disabled stub unless `-DNV_RS_GPL_HWMON=1` is passed; RM/procfs telemetry paths remain active.
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so `nvidia_rs.ko` imports zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Upstream Linux exports `hwmon_device_register_with_info` as `EXPORT_SYMBOL_GPL`.
- **Suspect it when:** `lm-sensors` or `/sys/class/hwmon/` does not show an `nvdriver` hwmon node on a default non-GPL build.
- **Code:** `kernel-open/nvidia/hwmon_adapter.c` (`stock divergence SD-5221`).
- **Status:** open (opt-in via `-DNV_RS_GPL_HWMON=1`).

### SD-5243: Non-GPL fallbacks in `rmapi_node.c` for PID namespaces, class/sysfs nodes, IOMMU checks, and `gpu-prio` capability gating

- **Stock:** OGKM 580.178.04 (`kernel-open/nvidia/nv.c`, `kernel-open/nvidia/nv-vm.c`, `kernel-open/nvidia/nv-procfs.c`) builds with `MODULE_LICENSE("Dual MIT/GPL")` and links against `EXPORT_SYMBOL_GPL` `find_vpid`/`pid_task`/`init_user_ns`, `file_ns_capable()`, `class_create`/`device_create`, `sysfs_create_link_nowarn`, `iommu_get_domain_for_dev()`, `pat_enabled()`, and `split_page()`.
- **nvdriver:** Default non-GPL `KBUILD_MODNAME` builds gate PID namespace, class-device, sysfs, and IOMMU hooks behind `-DNV_RS_GPL_PID_NS=1`, `-DNV_RS_GPL_CLASS_DEVICE=1`, `-DNV_RS_GPL_SYSFS=1`, and `-DNV_RS_GPL_IOMMU=1`, and unconditionally use non-GPL equivalents under `KBUILD_MODNAME` for `gpu-prio` opener capability checks (`file->f_cred->user_ns->level == 0` + `cap_raised()`), `NV_RS_SYSTEM_PERCPU_WQ` delayed work, and order-0 page allocation fallback.
- **Write-combining on x86 is kept:** the page protection and the PAT check come from `cachemode2protval()` (`EXPORT_SYMBOL`),
  which gives the same bits as `pgprot_writecombine()`.
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so `rmapi_node.o` imports zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux exports these kernel helpers as `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Per-GPU node:** without a class device, `/dev/nvidia-rs-rmapi-gpu<N>` is registered as a misc device (dynamic minor of major 10, `/sys/class/misc/nvidia-rs-rmapi-gpu<N>`, the PCI device as parent) with the same name, the GPU's number `<N>` in the name and the `NVreg_DeviceFile*` mode; the same happens when `device_create` fails in a `-DNV_RS_GPL_CLASS_DEVICE=1` build. Stock's `/dev/nvidia<N>` is 195:`<N>`; ours is bound over it by name (VFIO guest init, `tools/bind_dev_nodes.sh`), so the number does not matter there. `misc_open()` holds the kernel's `misc_mtx` around `.open`, so the misc node's open does not wait for a closed entry gate (SD-39) and fails with `-EAGAIN` instead. Without this fallback a default build made no node at all after #5365 and libcuda/NVML saw no GPU (`cuInit` 100, #5465).
- **Suspect it when:** Cross-PID `gpu-prio` tracking, LSM capability checks on `/proc/driver/nvidia/gpu-prio`, `/sys/module/nvidia` symlink, or compat class devnodes behave differently on a default non-GPL build; an open of `/dev/nvidia<N>` returns `EAGAIN` during system sleep or a GPU reset on a default build; `/dev/nvidia-rs-rmapi-gpu<N>` is missing (check dmesg for `no class device for /dev/nvidia-rs-rmapi-gpu` and for a failed `misc_register`);
  freed system memory is rarely reused from the high-order pools, because fresh allocations are single pages and the
  pools only take aligned contiguous runs (at least 32 pages for the write-combined pool, 16 for the write-back pool).
- **Code:** `kernel-open/nvidia/rmapi_node.c` (`stock divergence SD-5243`; `nv_rs_rmapi_gpu_devnode_create`, `nv_rs_rmapi_gpu_misc_open_entry`).
- **Status:** open (opt-in via `-DNV_RS_GPL_PID_NS=1`, `-DNV_RS_GPL_CLASS_DEVICE=1`, `-DNV_RS_GPL_SYSFS=1`, `-DNV_RS_GPL_IOMMU=1`; the order-0 fallback has no opt-in macro).

### SD-5247: Default module builds disable HMM/MMU-notifier, kernel tracepoint registration, and HDA codec dynamic-power wake

- **Stock:** OGKM 580.178.04 / 615.71.09 (`kernel-open/nvidia-uvm/uvm_hmm.c`, `kernel-open/nvidia/nv.c`, tracepoints) builds with `MODULE_LICENSE("Dual MIT/GPL")` and links against `EXPORT_SYMBOL_GPL` HMM mirror (`hmm_range_fault`, `mmu_interval_notifier_*`), tracepoint registration, and `pm_runtime_*` HDA codec wake symbols.
- **nvdriver:** Every default `KBUILD_MODNAME` module build (regardless of `MODULE_LICENSE`) compiles `hmm_adapter.c` against its non-HMM fallback (returning `-EOPNOTSUPP` for notifier registration, which the UVM caller translates to refusing pageable access), compiles `nv_rs_trace.c` emitters as no-ops, and makes `nv_rs_modeset_audio_dynamic_power_get()` return `0` without waking HDA codec children, unless `-DNV_RS_GPL_HMM=1`, `-DNV_RS_GPL_TRACEPOINTS=1`, or `-DNV_RS_GPL_PM_RUNTIME=1` is passed (which requires a GPL-compatible `MODULE_LICENSE`).
- **Why:** Required for #5214 (`LicenseRef-MITNC-1.1` module licensing) so these objects import zero `EXPORT_SYMBOL_GPL` kernel symbols.
- **Stock's likely reason:** Guess: upstream Linux marks HMM mirror, tracepoint registration, and runtime-PM device-link symbols `EXPORT_SYMBOL_GPL`; stock avoids `modpost` failure via dual MIT/GPL module licensing.
- **Suspect it when:** Pageable HMM UVM fault servicing (`uvm_r620_faults=3`) fails to register pageable access, `trace-cmd record -e nvidia_rs` records no events, or HDMI/DP HDA audio codecs stay runtime-suspended during display bring-up on a default module build.
- **Code:** `kernel-open/nvidia/hmm_adapter.c`, `kernel-open/nvidia/nv_rs_trace.c`, `kernel-open/nvidia/nv_rs_trace.h`, `kernel-open/nvidia/modeset_iface_exports.c` (`stock divergence SD-5247`).
- **Status:** open (opt-in via `-DNV_RS_GPL_HMM=1`, `-DNV_RS_GPL_TRACEPOINTS=1`, `-DNV_RS_GPL_PM_RUNTIME=1` with a GPL-compatible module license).

## Tesla P4 NVML reporting

### SD-5487: a Tesla P4's current P-state comes from its live clocks and the VBIOS P8 level

- **Stock:** 580.178.04 `_nv058389rm` (`NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE`, `0x20802068`) returns the P-state of the
  performance level stored as current, which the PMU's P-state sequencer sets; no clock is read for it.
- **nvdriver:** The pre-GSP Tesla P4 (`10de:1bb3`) has no P-state sequencer here. With its VBIOS P-state table read
  (`GpuFacts::tesla_clocks`), the driver answers P8 only while the live GPC clock (NAFLL request `0x132a58`) is at most
  the table's P8 graphics maximum plus two NDIV steps (455.5 + 25.3 MHz) and the last valid live memory clock, when
  there is one, is nearer the P8 memory clock (405 MHz) than the P0 one (3003 MHz). Otherwise P0. The idle governor's
  low-power flag still means P8. Without the table, and on other boards, the NDIV-74 cutoff stays. The same P-state goes
  to hwmon and to the board-power inputs.
- **Why:** The P4's P0 level starts at its P8 graphics clock (GPC2CLK 911..3062 MHz in P0, 911 MHz in P8, `0x2080a0a7`
  [O]), so the earlier cutoff (GPC below 936 MHz means P8) called a P4 running P0 at its 885 MHz base clock P8. The
  memory clock is the clock that differs between the two levels.
- **Stock's likely reason:** Guess: stock knows the level it asked the PMU for, so it has no need to infer it.
- **Suspect it when:** `nvidia-smi --query-gpu=pstate` on a P4 differs from what its clocks say (P8 with the memory at
  3003 MHz, or P0 with both clocks at their P8 values), or a P4 shows P0 with its graphics clock between 481 and
  936 MHz and its memory clock at 405 MHz where stock would not run.
- **Code:** `GpuFacts::tesla_p4_pstate_index` and `GpuFacts::pstate_index_at` in `src/nvidia/src/rmapi/gpu.rs`
  (`stock divergence SD-5487`); the hwmon P-state in `update_live_telemetry`, `src/nvidia/kernel/rmapi_node.rs`.
- **Status:** open.

### SD-5487b: pre-GSP chips other than GP104 read the GPU's link registers from PCI config space

- **Stock:** 580.178.04 pre-GSP RM reads the GPU's own Link Capabilities and Link Control/Status for
  `NV2080_CTRL_CMD_BUS_GET_INFO(_V2)` with `GPU_BUS_CFG_RD32` (`kbifGetGpuLinkCapabilities`,
  `kbifGetGpuLinkControlStatus`, `kernel_bif.c`), which on GM107 and later is `gpuReadBusConfigReg_GM107`
  (`kern_gpu_gm107.c`): a BAR0 read of the `NV_PCFG` mirror at `0x88000 + offset` (`0x88084`, `0x88088`).
- **nvdriver:** GP104 reads those two words from the BAR0 mirror (`LinkCaps::with_pcfg_mirror`) and keeps the config-space
  words only when a mirror word is unusable (PRI error, all ones, no speed or width). Every other pre-GSP chip reads them
  with Linux config cycles (`nv_rs_ga10x_link_caps`). With no usable reading at all, the replies fall back to a fixed
  Gen3 x16 (`0x1103_0100`) as before.
- **Why:** The GP104 change came with a P4 hardware check; the other chips keep the path they were validated on. On
  bare metal the two sources hold the same link.
- **Stock's likely reason:** Guess: the mirror needs no OS config access and works the same in a guest.
- **Suspect it when:** `nvidia-smi --query-gpu=pcie.link.gen.current,pcie.link.width.current` on a pre-GSP card other
  than GP104 differs from `lspci -vvv` LnkSta read on the host, typically in a VM guest, or shows Gen3 x16 on a link that
  is not.
- **Code:** `refresh_live_pcie_link_caps` in `src/nvidia/kernel/rmapi_node.rs` (`stock divergence SD-5487b`);
  `LinkCaps::with_pcfg_mirror` in `src/nvidia/src/gpu/cpu_rm_info.rs`.
- **Status:** open.

## GP106 early flush-timeout diagnostic

### SD-5362: `gp106_early::flush_timeout_diagnostic` skips `0x15f8` write on PRI-fault or bus-loss readbacks

- **Stock:** In 580.178.04 `_nv013562rm(gpu, 1)` (`_nv030690rm` and `_nv031191rm`, reading and setting bit 0 of BAR0 `0x15f8` `FLUSH_RECOVERY`), both BAR0 readbacks are consumed as raw words without checking for NVIDIA PRI-error (`0xbad0_0000..=0xbadf_ffff`) or PCIe bus-loss (`0xffff_ffff`) words, and the second read is unconditionally OR'd with `1` and written back to `0x15f8`.
- **nvdriver:** Both `FLUSH_RECOVERY` (`0x15f8`) reads go through `bar0_poll::read32_checked`. A fault on the first read returns before the second read. A fault on either read returns `INVALID_STATE` (`0x40`) without writing `0x15f8` or updating the recovery audit counters.
- **Why:** On a PRI fault or lost PCIe link, masking bit 0 or writing `value | 1` back would corrupt recovery accounting and issue an unconditional register write against a faulted or absent GPU aperture.
- **Stock's likely reason:** Guess: stock assumes the BAR0 aperture is accessible during the early flush-timeout diagnostic hook and relies on higher-level surprise-removal / error handling.
- **Suspect it when:** `EarlyHooks::flush_timeout_diagnostic` returns `NV_ERR_INVALID_STATE` (`0x40`) and skips the `0x15f8` write when reading `FLUSH_RECOVERY`.
- **Code:** `src/nvidia/src/gpu/gp106_early.rs` (`flush_timeout_diagnostic`, comment `stock divergence SD-5362`).
- **Status:** open.

## GP104 copy-engine PCE2LCE/GRCE programming

### SD-5610: `gp104_ce::program_pce2lce_and_grce_config` omits stock `_nv047869rm` diagnostic tail-call

- **Stock:** 580.178.04 `nv-kernel.o_binary` `_nv019053rm` (`0x16a380`, 682 B) ends with a tail-call to
  `_nv047869rm` at `0x16a625` logging diagnostic tag `0x01841100` along with the programmed
  `NV_PCE_PCE2LCE_CONFIG0` (`0x10_402c`) and `NV_PCE_GRCE_CONFIG` (`0x10_4034`) register values.
- **nvdriver:** `program_pce2lce_and_grce_config` returns `Ok((pce2lce, grce_cfg))` directly after
  the `0x10_4034 = 0 -> 0x10_402c -> 0x10_4034` write sequence without calling `_nv047869rm` or
  taking a diagnostic sink.
- **Why:** Keeps the standalone `gp104_ce` helper API minimal and consistent with the other helpers
  in `gp104_ce.rs`, returning the programmed register pair so callers may log it if desired.
- **Stock's likely reason:** Guess: stock emits the programmed PCE2LCE/GRCE configuration through its
  global RM diagnostic/trace sink for bring-up visibility.
- **Suspect it when:** a GP104 bring-up trace lacks the `0x01841100` diagnostic record after
  PCE2LCE/GRCE override programming.
- **Code:** `src/nvidia/src/gpu/gp104_ce.rs` (`program_pce2lce_and_grce_config`, comment `stock divergence SD-5610`).
- **Status:** open.

## Voltage equations (VFE) of Pascal and Volta

### SD-5563: the VFE evaluator refuses some inputs that stock's PMU program calculates

- **Stock:** the evaluator of the PMU programs of 580.178.04 (GP100 `0x15700`, GP102 to GP108 `0x1fb2c`, GV100
  `0x1bf6a`) checks none of these: a range that is upside down gives one of its ends, an infinite value is limited like any
  other, and an answer that does not fit the 32-bit result becomes another number (3e9 gives -1294967296). The start
  program in the VBIOS adds the parts of a type 4 equation in 32 bits without a check.
- **nvdriver:** `vfe_eval` refuses a range that is upside down, a coefficient or a value that is not finite, an answer of
  2^31 or more or of -2^31 or less (also exactly -2^31, which would fit), a type 4 equation with a negative low end, and a
  type 4 sum that does not fit 32 bits. Where it takes the range of a variable in whole numbers (a type 4 equation and
  the speed fuse of a V/F curve), it refuses a range that is not finite or outside 32 bits. It also refuses more than 8
  levels of variables and more than 256 steps.
- **Why:** such a voltage or clock is wrong, and no known VBIOS needs it. In the tables of 369 VBIOS images (70 different
  ones) one GP107 image has one such equation, with coefficients that are not numbers.
- **Stock's likely reason:** Guess: NVIDIA checks the tables when it makes the VBIOS.
- **Suspect it when:** a GV100 reports that the V/F curve of the card is not used, or a GP100 rail limit is an error,
  with a VBIOS that is not among these.
- **Code:** `src/nvidia/src/gpu/vfe_eval.rs` (`evaluate`, `boot_uv`, `fuse_in_range`; comment `Stock divergence SD-5563`).
- **Status:** open.

### SD-5581: one number of the added notebook equation is 0, and a listed board without the equations is refused

- **Stock:** `_nv051029rm` of 580.178.04 adds equation `0x94` on six notebook boards (GTX 1070 and 1080 class). It makes the
  equation in memory on the stack and writes its limits, `c0` and `c1`, but never `c2`. The PMU gets what that memory held
  before. `_nv051029rm` and `_nv051030rm` stop at an equation that is missing and leave the changes that they made before it.
- **nvdriver:** `c2` is 0. This is our choice, not a number of stock. The voltage is then 377.5 mV less 0.18125 mV for each
  unit of the speed fuse. A board of the lists that lacks one of the equations has no V/F tables (`NOT_SUPPORTED`).
  A listed notebook board whose VBIOS table ends before row `0x94` is refused too; stock can add the equation after the
  end of the table.
- **Why:** there is no number of stock to copy, and with 0 the other two numbers give a line that stays useful between its
  limits (12.5 and 68.75 mV). Half of the changes would give wrong voltages. All 29 known VBIOS images of these boards have
  all the equations.
- **Stock's likely reason:** Guess: the memory is usually 0, so nobody saw it.
- **Suspect it when:** the voltage of a notebook GTX 1070 or 1080 is different from the one with stock at the same clock.
- **Code:** `src/nvidia/src/gpu/gp107_vfe_boards.rs` (`BoardEquations::of`, `BoardEquations::apply`; comments
  `Stock divergence SD-5581`).
- **Status:** open.

## WPR segment table preflight
### SD-3844: GP107/GP102 NVDEC WPR composition rejects 32-bit segment-sum wrap-around and out-of-image offsets
- **Stock:** 580.178.04 `_nv043182rm` accumulates NVDEC segment table (`Falcon +0x3d8`) ucode and data sizes using wrapping
  32-bit addition (`lsf_entry::Segments::parse`) without rejecting wrapping sums or out-of-image segment offsets at the
  segment-table parser boundary.
- **nvdriver:** `gp107_wpr::compose_pmu_clients` validates NVDEC segment tables through `lsf_entry::Segments::parse_checked`
  during preflight, rejecting any 32-bit sum overflow or `(offset, size)` range extending past the supplied image length
  (including zero-sized ranges whose offset exceeds the image, nonzero `bootloader_code_offset`, overlapping non-empty segments, application counts above `MAX_CHECKED_APPLICATIONS` (32) to bound overlap checking to O(1), and empty descriptors with zero `bootloader_code_size`) before clearing the output WPR buffer. `Segments::parse`
  remains unchanged for callers that require stock wrapping parity.
- **Why:** security hardening — a crafted or corrupted NVDEC segment descriptor whose sums wrap 32-bit arithmetic or point
  `bootloader_data_offset` past `image_bytes` would otherwise pass aggregate bounds checks and emit an invalid LSB header
  or overlapping WPR placement.
- **Stock's likely reason:** Guess: stock trusts signed local firmware bundles and performs raw C `NvU32` addition.
- **Suspect it when:** a valid NVIDIA NVDEC firmware image fails GP107/GP102 WPR composition with `Error::Firmware` due to
  an out-of-range offset or wrapping segment sum.
- **Code:** `src/nvidia/src/gpu/lsf_entry.rs` (`Segments::parse_checked`), `src/nvidia/src/gpu/gp107_wpr.rs` (`nvdec_entry`,
  comments `stock divergence SD-3844`).
- **Status:** intentional hardening.
### SD-3844b: GP107/GP102 3-client GR-only WPR layout (`compose`) uses eager SEC2 and FECS-first ordering
- **Stock:** 580.178.04 `_nv043236rm` / `_nv043182rm` builds full PMU-managed Pascal WPR images in `[GPCCS(3), FECS(2), PMU(0), SEC2(7)]` (or `[NVDEC(4), GPCCS(3), FECS(2), PMU(0), SEC2(7)]`, plus `DPU(1)` when a display engine is present), with `bootstrap_owner = 7`, `PMU` eager (`lazy_bootstrap = 0`), and `SEC2` lazy (`lazy_bootstrap = 1`) without a fixed EMEM boot argument.
- **nvdriver:** `gp107_wpr::compose` retains a minimal 3-client GR-only layout (`[FECS(2), GPCCS(3), SEC2(7)]`) that omits PMU/NVDEC/DPU, boots SEC2 eagerly (`lazy: false`) with fixed EMEM argument `0x0100_0000`, and emits FECS before GPCCS. Full PMU-managed bring-up uses `gp107_wpr::compose_with_pmu` and `gp107_wpr::compose_pmu_clients`, which match stock `_nv043236rm` ordering and lazy/eager flags.
- **Why:** minimal graphics-only bring-up harnesses without a PMU falcon require SEC2 to boot eagerly via EMEM to bootstrap FECS and GPCCS directly.
- **Stock's likely reason:** Guess: stock always loads PMU as part of full RM bring-up and relies on PMU-coordinated lazy SEC2 loading.
- **Suspect it when:** a caller invokes `compose()` expecting stock PMU-managed WPR table ordering (`[3, 2, 0, 7]`) or lazy SEC2 flags instead of calling `compose_with_pmu` / `compose_pmu_clients`.
- **Code:** `src/nvidia/src/gpu/gp107_wpr.rs` (`compose`, comments `SD-3844b`).
- **Status:** intentional minimal-mode layout.
### SD-3844c: GP107/GP102 WPR composition (`gp107_wpr`) enforces a common signing mode without a caller-supplied GPU debug flag
- **Stock:** 580.178.04 `_nv043197rm` checks only the 32-byte signature slot matching the GPU's live production or debug fuse mode (`wpr_blob::signed(sig, debug_mode)`) before admitting each Falcon to WPR.
- **nvdriver:** `gp107_wpr::{compose, compose_with_pmu, compose_pmu_clients}` take no `debug_mode` parameter and instead require that every selected client carry a non-zero signature in at least one shared mode (all production-signed or all debug-signed, rejecting mutually exclusive mixed prod/debug sets in preflight). Hardware ACR remains the cryptographic verifier for the board's actual fuse mode, while `wpr_blob.rs` retains the mode-parameterized path.
- **Why:** keeps the standalone `gp107_wpr` shadow-image composer API mode-agnostic for offline and pre-fuse-probe callers while still failing closed on inconsistent client sets that neither GPU mode can authenticate.
- **Stock's likely reason:** Guess: stock `OBJLSFM` already holds the live `OBJGPU` debug-mode flag from fuse state before building WPR.
- **Suspect it when:** a production-fused GPU is fed exclusively debug-signed firmware records and fails later at ACR authentication rather than during `gp107_wpr` shadow-image composition.
- **Code:** `src/nvidia/src/gpu/gp107_wpr.rs` (`SignatureModes`, `signed_for`, comments `SD-3844c`).
- **Status:** intentional caller-mode-agnostic preflight.
||||||| 4351ca48f
