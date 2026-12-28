# What a parked `nvidia_rs_rtN` looks like to monitoring

Every GPU that `nvidia_rs.ko` brings up gets a runtime kernel thread, `nvidia_rs_rt<slot>`, created in `kernel-open/nvidia/gpu_owner.c` (`kthread_create(runtime_kthread_fn, owner, "nvidia_rs_rt%d", slot)`). Between requests it parks in `nv_rs_runtime_park_wait()`.

This page is for people who run external watchdogs, launchers or health checks that look at process states. A parked runtime thread is **not** a hung driver.

## States by tree

| Tree | Park primitive | `ps` state | Load average |
|---|---|---|---|
| `59190a5d` (#614) and later | `wait_event_idle_timeout(…, 1000 ms)`: `TASK_IDLE` | `I` | not counted |
| before #614 | `wait_event_timeout(…)`: `TASK_UNINTERRUPTIBLE` | `D` | +1 per GPU |

The thread wakes at least once a second (the 1000 ms timeout) and re-checks `runtime_stop_req`, `runtime_gr_reset_state` and `runtime_hshub_pending_seq`. A park that lasts hours is normal while no work arrives.

## Unloading

Before `6435d651` (#513), the runtime thread's IRQ lease took a module reference (`try_module_get(THIS_MODULE)`). The module count therefore never reached zero while a GPU was up, and `rmmod nvidia_rs` failed with "in use" (#491, #528).

Since #513:
- `nv_rs_irq_prepare_internal()` does not pin the module for the runtime thread itself (`pin_module = !nv_rs_is_runtime_kthread()`).
- Teardown joins the thread with `kthread_stop()` and `put_task_struct()`.
- The only exception is a failed IRQ close: the IRQ owner then takes the module reference, so module text cannot disappear under a live handler.

## Guidance for watchdogs

- Do **not** treat "any `D`-state task whose name contains `nvidia`" as a wedge. On a pre-#614 module, that rule fires on every idle GPU. On any tree, it also fires on short, legitimate uninterruptible waits in other nvidia tasks.
- A useful wedge test, if one is needed:
  1. the task is in `D`;
  2. it is **not in the idle park itself**: `nvidia_rs_rt*` tasks are exempt only while `/proc/<pid>/wchan`
     is `nv_rs_runtime_park_wait`. A runtime thread that received a stop request leaves the park and takes
     `nv_rs_rm_api_lock()` (`gpu_owner.c:740`); if another task holds `rm_api` it sleeps in `D` under the
     same `nvidia_rs_rt*` name, and that wait **is** a wedge candidate;
  3. `/proc/<pid>/wchan` and `/proc/<pid>/stack` (root) stay unchanged over a grace period of tens of seconds.

  Record the stack before acting on it.
- A detector must not reboot the machine by itself. Follow the escalation in `AGENTS.md` §2: stop GPU work, collect stacks, and let a person decide.
- To see the state: `ps -eo pid,stat,wchan:32,comm | grep nvidia_rs_rt`.

## Provenance

- [A] Read from `kernel-open/nvidia/gpu_owner.c` and `kernel-open/nvidia/irq_adapter.c` at `900e2cf1`, and from the commits named above.
- Not verified on silicon for this page. It describes code, not a measurement.
- A downstream launcher that rebooted on the pre-#614 `D` state is the reason this page exists.
