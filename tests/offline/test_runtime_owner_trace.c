// Single-thread deterministic host schedule. No kernel headers or device access.
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "worker_state.inc"

#ifdef NDEBUG
#error "Worker trace requires active assertions"
#endif

typedef uint32_t u32;
typedef uint64_t u64;
struct task_struct { int result; unsigned puts; };
struct pm_state { bool suspended, resume_failed; };
struct nv_rs_pci { int id; bool aer_recovering; };
static bool nv_rs_pci_is_aer_recovering(struct nv_rs_pci *p) { return p ? p->aer_recovering : false; }
struct device;
static struct device *nv_rs_pci_device(struct nv_rs_pci *p) { (void)p; return NULL; }
struct nv_rs_gpu_owner {
    struct nv_rs_pci *pci;
    struct task_struct *runtime_task;
    struct pm_state *gpu;
    bool open_removing, aer_recovering;
    bool runtime_gr_reset_spin, runtime_gr_reset_lock, runtime_hshub_lock;
    int runtime_gr_reset_rc, runtime_hshub_rc;
    u64 runtime_hshub_pending_seq, runtime_hshub_claimed_seq, runtime_hshub_done_seq;
    u32 runtime_hshub_pending_cfg[4], runtime_hshub_cfg[4];
    unsigned runtime_gr_reset_done, runtime_hshub_done;
    int runtime_starting;
    enum nv_rs_worker_state worker_state;
    int key, runtime_error, runtime_gr_reset_state;
    bool runtime_parked, runtime_started, runtime_stopping, runtime_stop_req;
    bool runtime_lock, runtime_pm_parked, runtime_short_wait, runtime_idle_poll;
    int runtime_wq;
    unsigned runtime_ready, runtime_stopped, runtime_stop;
};

#define NV_RS_MAX_RUNTIME_OWNERS 2
static struct nv_rs_gpu_owner *nv_rs_runtime_owners[NV_RS_MAX_RUNTIME_OWNERS];
static struct task_struct *nv_rs_runtime_tasks[NV_RS_MAX_RUNTIME_OWNERS], *current;
static bool runtime_owner_lock, api, access, late_stop;
static bool hwmon_staged, hwmon_ready;
static struct nv_rs_gpu_owner *active;
static char trace[64];
static size_t length;
static unsigned waits, stop_wakes, stop_waits, pm_refs;

struct scenario {
    const char *name, *expected;
    int activate, revoke, cleanup, teardown, result;
    u32 slots;
    bool unparked, incomplete, fail_gr, fail_hshub, aer;
    int injected_join, expected_error;
};
static const struct scenario *test;

static void nv_rs_hwmon_worker_session_open(struct device *dev)
{
    (void)dev;
    assert(access && !api && !hwmon_staged && !hwmon_ready);
    hwmon_staged = true;
}

static void nv_rs_hwmon_worker_stop(struct device *dev)
{
    (void)dev;
    hwmon_staged = false;
    hwmon_ready = false;
}

static void nv_rs_hwmon_worker_ready(struct device *dev)
{
    (void)dev;
    assert(access && api && hwmon_staged && !hwmon_ready && !active->runtime_ready);
    hwmon_ready = true;
}

void record(struct nv_rs_pci *pci, unsigned char tag)
{
    assert(pci == active->pci && length + 1 < sizeof(trace));
    if (tag == 'G')
        assert(active->runtime_gr_reset_state == 2);
    if (tag == 'H')
        assert(active->runtime_hshub_claimed_seq == active->runtime_hshub_pending_seq &&
               active->runtime_hshub_claimed_seq);
    assert(api == (strchr("ARLDFCSQ", tag) != NULL));
    trace[length++] = tag;
    trace[length] = 0;
}

void nv_rs_hwmon_publish_gv100_thermal_limits(struct nv_rs_pci *pci, int32_t max_mc,
                                              int32_t crit_mc, bool thermal1_sets_max)
{
    assert(active->runtime_ready && active->runtime_parked && !active->runtime_stopping);
    assert(max_mc == 88031 && crit_mc == 90062 && thermal1_sets_max);
    record(pci, 'B');
}

#define completion_done(p) (*(p))
#define nv_rs_gpu_pm_is_suspended(gpu) ((gpu)->suspended)
#define nv_rs_gpu_pm_has_resume_failed(gpu) ((gpu)->resume_failed)
#define nv_rs_open_trace(tag) assert(active->runtime_stopped)
#define spin_lock mutex_lock
#define spin_unlock mutex_unlock
#define atomic_set_release smp_store_release
#define READ_ONCE(x) (x)
#define WRITE_ONCE(x, v) ((x) = (v))
#define smp_store_release(p, v) (*(p) = (v))
#define smp_load_acquire(p) (*(p))
#define atomic_read(p) (*(p))
#define dev_err(...) ((void)0)
static inline void _ignore_warn(const char *fmt, ...) { (void)fmt; }
#define dev_warn(dev, ...) (false ? _ignore_warn(__VA_ARGS__) : (void)0)
#define jiffies 1UL
#define time_before(a, b) ((a) < (b))
#define time_after_eq(a, b) ((a) >= (b))
#define msecs_to_jiffies(ms) (ms)
#define msleep(ms) assert(false)
#define wake_up(q) wake_runtime(q)
#define reinit_completion(p) (*(p) = 0)
#define NV_RS_WAIT_TIMEOUT(module, expired, ...) (expired)
#define try_wait_for_completion(p) try_wait_completion(p)
#define wait_for_completion_timeout(p, ms) wait_completion_timeout((p), (ms))
#define wait_event_idle_timeout(q, cond, ms) schedule_wait(owner, &(q), (cond), (ms))
#define NSEC_PER_MSEC 1000000U
#define ns_to_ktime(ns) (ns)
#define TASK_IDLE 0
#define __wait_event_hrtimeout(q, cond, ns, state) do { \
    assert((state) == TASK_IDLE && (ns) == NSEC_PER_MSEC); \
    schedule_wait(owner, &(q), (cond), 1U); \
} while (0)

static void check_stop_counts(unsigned expected)
{
    assert(stop_wakes == expected && stop_waits == expected && active->runtime_stop == expected);
}

static void wake_runtime(const int *wq)
{
    assert(wq == &active->runtime_wq && active->runtime_lock);
    assert(active->runtime_stopping && !active->runtime_started && active->runtime_stop_req);
    check_stop_counts(stop_wakes);
    ++stop_wakes;
}

static unsigned try_wait_completion(const unsigned *p)
{
    assert(p == &active->runtime_stopped && active->runtime_lock);
    return *p;
}

static unsigned wait_completion_timeout(const unsigned *p, unsigned long ms)
{
    unsigned done = try_wait_completion(p);
    assert(stop_wakes == stop_waits + 1 && active->runtime_stop == stop_wakes);
    assert(ms == (stop_waits ? 10000UL : 1UL));
    ++stop_waits;
    return ms && done;
}

static int atomic_cmpxchg(int *p, int old, int value)
{
    int before = *p;
    if (before == old)
        *p = value;
    return before;
}

static void mutex_lock(bool *held)
{
    assert(!*held);
    *held = true;
    // A stop between a request's first look at runtime_stop_req and the lock that it posts under.
    if (late_stop && held == &active->runtime_gr_reset_spin)
        active->runtime_stop_req = true;
}
static void mutex_unlock(bool *held) { assert(*held); *held = false; }
static bool mutex_trylock(bool *held)
{
    if (*held)
        return false;
    mutex_lock(held);
    return true;
}

static void nv_rs_rm_api_unlock(void)
{
    assert(!access && active->runtime_ready);
    mutex_unlock(&api);
    record(active->pci, 'W');
}

static void nv_rs_rm_api_lock(void)
{
    assert(active->runtime_stop_req);
    mutex_lock(&api);
    record(active->pci, 'L');
}

// The worker boots with one runtime-PM reference and is without it only while it is marked parked.
static void nv_rs_pci_power_put_autosuspend(struct nv_rs_pci *pci)
{
    assert(pci == active->pci && active->runtime_pm_parked && pm_refs == 1);
    --pm_refs;
}

static void nv_rs_pci_power_get_noresume(struct nv_rs_pci *pci)
{
    assert(pci == active->pci && active->runtime_pm_parked && !pm_refs);
    ++pm_refs;
}

// Only runtime_stopped (complete_all) is waited on. Other counts record signals.
static void complete(unsigned *p)
{
    assert(*p < UINT_MAX);
    ++*p;
    if (p == &active->runtime_ready) {
        assert(access == active->runtime_parked);
        assert(hwmon_ready == (access && !test->aer));
        assert(active->runtime_error == (access ? 0 : test->unparked ? -EIO : test->result));
        record(active->pci, access ? 'R' : 'E');
    } else if (p == &active->runtime_gr_reset_done) {
        assert(active->runtime_gr_reset_spin && !active->runtime_gr_reset_state);
        assert(active->runtime_gr_reset_rc ==
               (active->runtime_stop_req ? -ENODEV : test->fail_gr ? -5 : 0));
        record(active->pci, 'g');
    } else if (p == &active->runtime_hshub_done) {
        assert(active->runtime_gr_reset_spin && !active->runtime_hshub_claimed_seq &&
               active->runtime_hshub_done_seq == active->runtime_hshub_pending_seq);
        assert(active->runtime_hshub_rc ==
               (active->runtime_stop_req ? -ENODEV : test->fail_hshub ? -5 : 0));
        record(active->pci, 'h');
    } else {
        assert(p == &active->runtime_stop && active->runtime_lock && *p == stop_wakes);
    }
}

static void complete_all(unsigned *p)
{
    assert(p == &active->runtime_stopped && !runtime_owner_lock);
    assert(!nv_rs_runtime_owners[1] && !nv_rs_runtime_tasks[1]);
    *p = UINT_MAX;
    record(active->pci, 'X');
}

static int nv_rs_pci_call_while_operational(struct nv_rs_pci *pci,
                                            void (*publish)(void *), void *ctx)
{
    assert(!runtime_owner_lock);
    assert(pci == (publish ? active : nv_rs_runtime_owners[0])->pci);
    if (publish && api)
        record(pci, 'A');
    if (!test->revoke && publish) {
        mutex_lock(&access);
        publish(ctx);
        mutex_unlock(&access);
    }
    return test->revoke;
}

static void check_task_ref(const struct task_struct *task)
{
    assert(task == current && !task->puts && active->runtime_lock);
}

static int kthread_stop(struct task_struct *task)
{
    check_task_ref(task);
    assert(active->runtime_stopped);
    check_stop_counts(stop_wakes);
    record(active->pci, 'J');
    return test->injected_join ? test->injected_join : task->result;
}

/* The worker reaches its park loop only after kthread_stop() was requested, so the
 * loop exits at once here. The blocking park is covered by gpu_owner_host with threads. */
static bool kthread_should_stop(void)
{
    return true;
}
#define TASK_RUNNING 0
#define TASK_INTERRUPTIBLE 1
#define set_current_state(state) do { (void)(state); } while (0)
#define __set_current_state(state) do { (void)(state); } while (0)
static void schedule(void)
{
    assert(!"the park loop must not block in the single-thread schedule");
}
static void schedule_wait(struct nv_rs_gpu_owner *, const int *, bool, unsigned);
extern int mock_hold(struct nv_rs_pci *, int, int, u32, int, bool, bool, bool);

static int nv_rs_gpu_first_open(int *key)
{
    assert(key == &active->key);
    if (active->runtime_stopped) {
        // Detect entry only. Never restart the worker from a diagnostic probe.
        record(active->pci, 'O');
        return -ECANCELED;
    }
    assert(hwmon_staged == !test->revoke && !hwmon_ready);
    if (test->aer) {
        active->pci->aer_recovering = true;
        nv_rs_hwmon_worker_stop(nv_rs_pci_device(active->pci));
    }
    if (test->unparked)
        return 0;
    mutex_lock(&api);
    int rc = mock_hold(active->pci, test->activate, test->cleanup, test->slots, test->teardown,
                       test->incomplete, test->fail_gr, test->fail_hshub);
    mutex_unlock(&api);
    return rc;
}

#include "worker.inc"

static void check_reuse(struct nv_rs_gpu_owner *owner)
{
    owner->runtime_started = true;
    assert(open_gpu_locked(owner) == 0);
    // Between the two release stores in stop_impl, reuse would otherwise win.
    owner->runtime_stopping = true;
    assert(open_gpu_locked(owner) == -EBUSY);
    owner->runtime_stopping = false;
}

static void stop_worker(struct nv_rs_gpu_owner *owner)
{
    assert(!nv_rs_gpu_owner_runtime_stop_impl(owner, 1, false, NULL));
    check_stop_counts(1);
    assert(owner->runtime_stopping && owner->runtime_task == current);
    assert(open_gpu_locked(owner) == -EBUSY);
    mutex_lock(&owner->runtime_lock);
    assert(!nv_rs_gpu_owner_runtime_reclaim_locked(owner));
    mutex_unlock(&owner->runtime_lock);
}

static void schedule_wait(struct nv_rs_gpu_owner *owner, const int *wq, bool pending, unsigned ms)
{
    if (ms == 1000) { // nv_rs_runtime_wait_stop(): only the wake of the stop is modelled
        assert(owner == active && wq == &owner->runtime_wq && pending && owner->runtime_stop_req);
        return;
    }
    assert(owner == active && wq == &owner->runtime_wq && !api && !runtime_owner_lock && !access);
    assert(ms == (waits == 1 ? 50U : (waits == 3 ? 1U : 200U)));
    assert(owner->runtime_ready && owner->runtime_parked);
    assert(owner->runtime_pm_parked && !pm_refs);
    switch (++waits) {
    case 1: // timeout
        assert(!pending);
        if (owner->pci->aer_recovering) {
            assert(open_gpu_locked(owner) == -EBUSY && !hwmon_ready);
            owner->pci->aer_recovering = false;
        }
        check_reuse(owner);
        nv_rs_runtime_set_short_wait(owner->pci, true, false);
        { struct task_struct other = {0}; current = &other; nv_rs_runtime_set_short_wait(owner->pci, false, true); }
        current = owner->runtime_task;
        assert(owner->runtime_short_wait && !owner->runtime_idle_poll);
        break;
    case 2: // competing requests, after a fast tick
        nv_rs_runtime_set_short_wait(owner->pci, false, false);
        owner->runtime_gr_reset_state = 1;
        owner->runtime_hshub_pending_seq = owner->runtime_hshub_done_seq + 1;
        break;
    case 3:
        assert(pending && owner->runtime_hshub_pending_seq > owner->runtime_hshub_done_seq);
        assert(owner->runtime_gr_reset_done == 1 && !owner->runtime_gr_reset_spin);
        nv_rs_runtime_set_short_wait(owner->pci, false, true);
        break;
    case 4: // model the stop caller while the worker is asleep
        owner->runtime_gr_reset_state = 1;
        owner->runtime_hshub_pending_seq = owner->runtime_hshub_done_seq + 1;
        assert(owner->runtime_hshub_done == 1);
        stop_worker(owner);
        break;
    default:
        assert(false);
    }
}

static void check_admission(struct pm_state *pm)
{
    // No worker task here, so the task fallback cannot hide a missing gate.
    struct nv_rs_pci pci = {.id = 1};
    struct nv_rs_gpu_owner owner = {.pci = &pci, .gpu = pm};
    active = &owner;
    owner.open_removing = true;
    assert(open_gpu_locked(&owner) == -ENODEV);
    owner.open_removing = false;
    pci.aer_recovering = true;
    assert(open_gpu_locked(&owner) == -EBUSY);
    pci.aer_recovering = false;
    owner.runtime_starting = 1;
    assert(open_gpu_locked(&owner) == -EBUSY);
    owner.runtime_starting = 0;
    owner.runtime_started = true;
    pm->suspended = true;
    assert(open_gpu_locked(&owner) == -EBUSY);
    pm->resume_failed = true;
    assert(open_gpu_locked(&owner) == 0);
    *pm = (struct pm_state){0};
    active = NULL;
}

// The stop has answered both requests that the worker had not taken yet.
static void check_refused(const struct nv_rs_gpu_owner *owner, unsigned answers)
{
    assert(!owner->runtime_gr_reset_state && !owner->runtime_hshub_claimed_seq &&
           owner->runtime_hshub_done_seq == owner->runtime_hshub_pending_seq);
    assert(owner->runtime_gr_reset_done == answers && owner->runtime_hshub_done == answers);
    assert(owner->runtime_gr_reset_rc == -ENODEV && owner->runtime_hshub_rc == -ENODEV);
}

static void check_late_requests(struct nv_rs_pci *pci)
{
    struct task_struct worker = {0};
    struct nv_rs_gpu_owner owner = {.pci = pci, .runtime_task = &worker, .runtime_parked = true};
    active = nv_rs_runtime_owners[1] = &owner;
    current = &worker;
    // A request that the worker will not see any more is not posted, and its caller does not wait.
    late_stop = true;
    assert(nv_rs_runtime_request_gr_reset(pci) == -ENODEV);
    assert(owner.runtime_stop_req && !owner.runtime_gr_reset_state);
    assert(!owner.runtime_gr_reset_spin && !owner.runtime_gr_reset_lock);
    owner.runtime_stop_req = false;
    assert(nv_rs_runtime_request_hshub_update(pci, 1, 2, 3, 4) == -ENODEV);
    assert(owner.runtime_stop_req && !owner.runtime_hshub_pending_seq &&
           !owner.runtime_gr_reset_spin && !owner.runtime_hshub_lock);
    late_stop = false;
    // The other park, which has no caller today, answers what was posted before the stop too.
    owner.runtime_gr_reset_state = 1;
    owner.runtime_hshub_pending_seq = 1;
    nv_rs_runtime_wait_stop(pci);
    check_refused(&owner, 1);
    nv_rs_runtime_owners[1] = NULL;
    current = NULL;
    active = NULL;
}

static void join_worker(struct nv_rs_gpu_owner *owner, bool removal)
{
    check_stop_counts(1);
    check_refused(owner, 2);
    assert(owner->runtime_stopping && owner->runtime_task == current && !current->puts);
    assert(!nv_rs_runtime_stop_pending(owner));
    assert(open_gpu_locked(owner) == -ECANCELED);
    if (removal) {
        int stop_err = 1;
        assert(nv_rs_gpu_owner_runtime_stop_impl(owner, 0, true, &stop_err));
        check_stop_counts(2);
        assert(stop_err == test->expected_error);
    } else {
        mutex_lock(&owner->runtime_lock);
        assert(nv_rs_gpu_owner_runtime_reclaim_locked(owner));
        mutex_unlock(&owner->runtime_lock);
        check_stop_counts(1);
    }
    assert(!owner->runtime_lock && !owner->runtime_task && !owner->runtime_stopping);
    assert(!owner->runtime_parked && !current->puts);
    assert(owner->runtime_error == test->expected_error);
}

static bool run_scenario(struct pm_state *pm, struct nv_rs_pci *target, bool removal)
{
    struct task_struct worker = {0};
    struct nv_rs_gpu_owner owner = {
        .pci = target, .runtime_task = &worker, .gpu = pm,
        .runtime_error = 1,
        .runtime_hshub_pending_cfg = {1, 2, 3, 4},
    };
    active = nv_rs_runtime_owners[1] = &owner;
    current = nv_rs_runtime_tasks[1] = &worker;
    assert(!api);
    length = waits = stop_wakes = stop_waits = 0;
    pm_refs = 1;
    struct nv_rs_gpu_owner *peer = nv_rs_runtime_owners[0];
    assert(nv_rs_runtime_park_wait(peer->pci) == test->revoke);
    assert(!peer->runtime_ready && !api);
    assert(open_gpu_locked(active) == -EBUSY);
    worker.result = runtime_kthread_fn(active);
    assert(worker.result == test->result);
    assert(owner.runtime_error == (test->unparked ? -EIO : test->result));
    assert(owner.runtime_ready == 1 && owner.runtime_stopped == UINT_MAX && !api);
    assert(!hwmon_staged && !hwmon_ready);
    assert(pm_refs == 1 && !owner.runtime_pm_parked);
    bool parked = owner.runtime_parked;
    if (parked)
        join_worker(&owner, removal);
    else
        check_stop_counts(0);
    printf("%s  %s  worker=%d owner=%d join=%s\n", test->name, trace, worker.result,
           owner.runtime_error, !parked ? "starter omitted" : removal ? "removal" : "reclaim");
    assert(strcmp(trace, test->expected) == 0);
    current = NULL;
    active = NULL;
    return parked;
}

void run_cases(void)
{
    static const struct scenario cases[] = {
        {"park, tick, competing wakes, bounded stop", "ARWBTGgNHhghLDFXOJ", .result = 0},
        {"GR callback fails", "ARWBTGgNHhghLDFXOJ", .fail_gr = true},
        {"activation fails", "DFEX", .activate = -16, .result = -16},
        {"revoked before ready", "ADFEX", .revoke = -19, .result = -19},
        {"revoked and cleanup fails", "ADCSQFEX", .revoke = -19, .cleanup = -16,
         .slots = 0x63, .teardown = -22, .result = -19},
        {"late cleanup and slots fail", "ARWBTGgNHhghLDCSQFXOJ", .cleanup = -16, .slots = 0x63,
         .teardown = -22, .result = -16, .injected_join = -4, .expected_error = -16},
        {"late slots fail", "ARWBTGgNHhghLDSQFXOJ", .slots = 0x63, .result = -5, .expected_error = -5},
        {"stage teardown fails", "ARWBTGgNHhghLDFXOJ", .teardown = -22, .result = -22, .expected_error = -22},
        {"late join fails", "ARWBTGgNHhghLDFXOJ", .injected_join = -4, .expected_error = -4},
        {"unparked success", "EX", .unparked = true},
        {"incomplete PMU steps", "ARWBTGgNHhghLDFXOJ", .incomplete = true,
         .result = -5, .expected_error = -5},
        {"HSHUB callback fails", "ARWBTGgNHhghLDFXOJ", .fail_hshub = true},
        {"AER retires staged hwmon samples", "ARWBTGgNHhghLDFXOJ", .aer = true},
        {"revoked and teardown fails", "ADFEX", .revoke = -19, .teardown = -22, .result = -22},
    };
    struct pm_state pm = {0};
    struct nv_rs_pci target = {.id = 1}, peer = {.id = 2};
    struct task_struct other = {0};
    struct nv_rs_gpu_owner sibling = {.pci = &peer, .runtime_task = &other};
    nv_rs_runtime_owners[0] = &sibling;
    nv_rs_runtime_tasks[0] = &other;
    check_admission(&pm);
    check_late_requests(&target);
    for (size_t i = 0; i < sizeof(cases) / sizeof(*cases); i++) {
        test = &cases[i];
        if (run_scenario(&pm, &target, false))
            assert(run_scenario(&pm, &target, true));
        assert(nv_rs_runtime_owners[0] == &sibling && nv_rs_runtime_tasks[0] == &other);
    }
}
