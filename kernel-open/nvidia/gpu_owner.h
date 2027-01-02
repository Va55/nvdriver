/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GPU_OWNER_H
#define NV_RS_GPU_OWNER_H
#include "gpu_bridge.h"
struct nv_rs_gpu_owner;
struct nv_rs_client_vram_snapshot;
/* Open/remove path tracing (bring-up diagnostics, issue #24). */
int nv_rs_open_trace_enabled(void);
void nv_rs_open_trace(const char *where);
/* External GPU references pin module text; driver base refs do not. The final
 * put runs in active VFS/probe or exit-joined work context, which keeps current
 * callback code alive through the return after module_put. */
bool nv_rs_gpu_module_get(void);
void nv_rs_gpu_module_put(void);
void nv_rs_gpu_module_init_commit(void);
bool nv_rs_gpu_module_init_committed(void);
bool nv_rs_is_runtime_kthread(void);
int nv_rs_gpu_owner_queue_init(void);
/* Stop new owner creation first. Waits retained cleanup owners/timers, then
 * joins workers. Persistent cleanup errors deliberately prevent teardown. */
void nv_rs_gpu_owner_queue_destroy(void);
/* Takes the caller's PCI lease only on success; engine/IRQ state is quiescent. */
int nv_rs_gpu_owner_create(struct nv_rs_pci *, const struct nv_rs_probe_info *, struct nv_rs_gpu_owner **);
/* Exclusive probe owns a newly published owner through registration. */
int nv_rs_gpu_owner_register_open(struct nv_rs_gpu_owner *);
/* Block new diagnostic /dev/nvidia-rs-<bdf> opens and join any in-flight open callback. */
void nv_rs_gpu_owner_unregister_open(struct nv_rs_gpu_owner *);
bool nv_rs_gpu_owner_trylock_diagnostic_open(struct nv_rs_gpu_owner *owner);
void nv_rs_gpu_owner_unlock_diagnostic_open(struct nv_rs_gpu_owner *owner);
bool nv_rs_gpu_owner_wait_diagnostic_open(struct nv_rs_gpu_owner *owner, unsigned int timeout_ms);
/* Process context only; retires the prepared registry key, then may sleep
 * waiting for a sequence mutex. Caller holds no lock a sequence needs.
 * No owner access after return. Hardware must already be quiescent. */
void nv_rs_gpu_owner_remove(struct nv_rs_gpu_owner *);
/* Caller holds registry/removal serialization until acquiring its Rust lease. */
void *nv_rs_gpu_owner_state(struct nv_rs_gpu_owner *);
u64 nv_rs_gpu_owner_session_id(struct nv_rs_gpu_owner *);
struct nv_rs_pci *nv_rs_gpu_owner_pci_get(struct nv_rs_gpu_owner *);
unsigned int nv_rs_gpu_owner_pending(void);
unsigned int nv_rs_gpu_owner_retries(void);
/* Requires a retained owner. Diagnostic for operation/removal waiters. */
unsigned int nv_rs_gpu_owner_waiters(struct nv_rs_gpu_owner *);
/* Opt-in persistent runtime bring-up lifecycle (`runtime_engines=1`). */
bool nv_rs_runtime_engines(void);
bool nv_rs_pascal_cold_post_unverified(void);
bool nv_rs_gp100_cold_post(void);
unsigned int nv_rs_gp100_cold_fb(void);
bool nv_rs_gp100_signed_gr(void);
unsigned int nv_rs_gp100_events(void);
unsigned long nv_rs_gp100_events_lock(void);
void nv_rs_gp100_events_unlock(unsigned long flags);
/* Policy only; callers still require the exact target/profile/hash admission. */
bool nv_rs_preserve_tu106_bar1(void);
/* Owned immutable CPU bytes, 1..64 MiB, process context only. Output is
 * unchanged on every error; success computes SHA-256, not physical acceptance. */
int nv_rs_boot_input_sha256(const void *buffer, size_t bytes, u8 out[32]);
/* Opt-in storm-guarded PGRAPH-only PCI IRQ arming (`live_pci_irq=1`). */
bool nv_rs_live_pci_irq(void);
bool nv_rs_uvm_pma_window_enabled(void);
/* Opt-in GV100 clock gating: stock 580.178.04 OBJBUS Load clock-gating tables for the bus unit (#1803). */
u32 nv_rs_gv100_cg(void);
bool nv_rs_unlock_ada_tensor(void);
bool nv_rs_gsp_sleep_selftest(void);
void nv_rs_ada_tensor_unlock_log(u32 gpu_id, u8 status, u32 plm, u32 ss0, u32 ss1);
bool nv_rs_unlock_ada_tpc(void);
u32 nv_rs_ada_tpc_drop_ms(void);
void nv_rs_ada_tpc_unlock_log(u32 gpu_id, u8 status, u32 plm, u32 active_tpcs,
                              u32 candidate_tpcs, u32 detail);
bool nv_rs_unlock_nvenc_sessions(void);
bool nv_rs_disable_cuda_p2(void);
struct nv_rs_gsp_clk_snapshot {
    u32 gen;
    s32 gpc_offset_mhz;
    s32 mem_offset_mhz;
    u32 gpc_max_mhz;
    u16 gpc_map_len;
    u16 mem_map_len;
    u16 max_map_len;
    u16 _pad;
    u8 gpc_map[256];
    u8 mem_map[256];
    u8 max_map[256];
};
int nv_rs_gpc_clk_offset_mhz(void);
int nv_rs_mem_clk_offset_mhz(void);
u32 nv_rs_gpc_clk_max_mhz(void);
bool nv_rs_gsp_clk_any_override_configured(void);
void nv_rs_gsp_clk_override_snapshot(struct nv_rs_gsp_clk_snapshot *out);
void nv_rs_gsp_clk_override_schedule_retry(void);
void nv_rs_gsp_clk_override_exit(void);
bool nv_rs_dyn_bar1_p2p(void);
bool nv_rs_disable_ecc(void);
bool nv_rs_unpriv_profiling(void);
struct nv_rs_laptop_tgp_snapshot {
    u32 gen;
    u32 target_mw;
    u32 failclosed_epoch;
    u32 budget_gen;
    u8 allow_override;
    u8 _pad[3];
};
u32 nv_rs_laptop_tgp_override_gen(void);
void nv_rs_laptop_tgp_snapshot(struct nv_rs_laptop_tgp_snapshot *out);
void nv_rs_laptop_tgp_schedule_retry(bool reset_delay);
void nv_rs_laptop_tgp_on_power_transition(bool reset_budget, bool queue_immediate,
                                          bool force_rollback);
void nv_rs_laptop_tgp_exit(void);
bool nv_rs_v100_disable_dbi(struct nv_rs_pci *pci);
u32 nv_rs_v100_hbm_ndiv(void);
u32 nv_rs_v100_cilp(void);
size_t nv_rs_v100_hbm_ndiv_map_copy(u8 *out, size_t cap);
void nv_rs_hbm_clock_log(u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv, u32 lock_us);
void nv_rs_hbm_clock_backoff_log(u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv,
                                 u32 lock_us, u32 reason_mask);
void nv_rs_ecc_dbe_xid_log(u32 gpu_id, u64 delta_dbe, u64 total_dbe, u64 total_sbe,
                           u32 active_ndiv, u32 risen_subps);
void nv_rs_hbm_clock_outcome_log(u32 outcome, u32 requested_ndiv, u32 current_khz,
                                 u32 fault_kind, u32 fault_fbpa, u32 fault_value);
void nv_rs_hbm_clock_quiesce_abort_log(u32 gpu_id, u32 reason, u32 active_ndiv,
                                       u32 detail, u32 dbe_urgent, u32 streak);
u32 nv_rs_v100_hbm_ndiv_gen(void);
u32 nv_rs_v100_hbm_ndiv_map_gen(void);
u32 nv_rs_v100_p0_gpc_ndiv(void);
size_t nv_rs_v100_p0_gpc_ndiv_map_copy(u8 *out, size_t cap);
u32 nv_rs_v100_p0_volt_uv(void);
bool nv_rs_v100_pmu_volt(void);
bool nv_rs_v100_fan_control(void);
void nv_rs_fan_start_log(u32 gpu_id, u32 step, u32 status, bool open_fails);
bool nv_rs_v100_pmu_power(void);
bool nv_rs_v100_power_balance(void);
void nv_rs_pmu_power_log(u32 gpu_id, u32 stage, u32 a, u32 b, u32 c);
u32 nv_rs_force_pcie_gen(void);
u32 nv_rs_p4_gpc_ndiv(void);
void nv_rs_p4_clock_log(struct nv_rs_pci *pci, const char *what, u32 first, u32 second, bool hex);
bool nv_rs_idle_pstate(void);
u32 nv_rs_idle_pstate_delay_s(void);
u32 nv_rs_idle_pstate_gpc_khz(void);
bool nv_rs_idle_pcie_gen(void);
u32 nv_rs_pascal_tlb_ack(void);
bool nv_rs_ri_inforom(void);
u32 nv_rs_vram_limit_mb(void);
u32 nv_rs_gm107_elcg(void);
u32 nv_rs_v100_internal_vram_mb(void);
void nv_rs_p0_boost_log(u32 gpc_from_khz, u32 gpc_to_khz, u32 xbar_to_khz);
void nv_rs_power_floor_log(u32 gpu_id, u32 floor_khz, bool held, bool input_limits_unknown);
void nv_rs_p0_gpc_clamp_log(u32 gpu_id, u32 req_ndiv, u32 req_khz, u32 applied_ndiv, u32 applied_khz);
void nv_rs_volt_scale_log(u32 gpu_id, u32 load_st, u32 get_st, u32 set_st,
                          u32 boot_uv, u32 target_uv, u32 pwm_before, u32 pwm_after);
void nv_rs_pmgr_power_log(u32 gpu_id, u32 load_st, u32 poll_st, u32 ch0_mw, u32 ch7_mw);
bool nv_rs_nvlink_enabled(void);
void nv_rs_ada_tensor_unlock_log(u32 gpu_id, u8 status, u32 plm, u32 ss0, u32 ss1);
void nv_rs_nvlink_boot_log(u32 gpu_id, bool booted, u32 status, u32 dlcmd_mask, u32 safe_mask,
                           u32 cmd0_pll, u32 cmd0_phy);
void nv_rs_nvlink_link_log(u32 gpu_a, u32 link_a, u32 gpu_b, u32 link_b, u32 state_a, u32 state_b);
void nv_rs_nvlink_hshub_log(u32 gpu_id, u32 peer_id, u32 link_mask, u32 cfg0, u32 cfg1, u32 cfg2);
int nv_rs_gpu_owner_runtime_start(struct nv_rs_gpu_owner *owner);
int nv_rs_gpu_owner_runtime_stop(struct nv_rs_gpu_owner *owner);
int nv_rs_gpu_owner_runtime_stop_detail(struct nv_rs_gpu_owner *owner, bool *out_stopped);
bool nv_rs_gpu_owner_runtime_stop_bounded(struct nv_rs_gpu_owner *owner, unsigned int timeout_ms);
bool nv_rs_gpu_owner_runtime_active(struct nv_rs_gpu_owner *owner);
/* Snapshot of the dedicated worker lifecycle. The caller holds the owner alive. */
const char *nv_rs_gpu_owner_worker_state(const struct nv_rs_gpu_owner *owner);
/* Set by PCI probe after RM registration and before binding sysfs is installed. */
void nv_rs_gpu_owner_set_rm_minor(struct nv_rs_gpu_owner *owner, int minor);
/* The caller pins the PCI owner. Reads saved state and one published tuple. */
int nv_rs_gpu_owner_read_client_vram(const struct nv_rs_gpu_owner *owner,
                                    struct nv_rs_client_vram_snapshot *out);
/* Only the runtime worker can acquire a ticket. Zero bytes is a valid sample. */
u64 nv_rs_runtime_bar1_sample_begin(struct nv_rs_pci *pci);
void nv_rs_runtime_bar1_sample_publish(u64 ticket, u64 bytes);
void nv_rs_runtime_bar1_sample_retire(u64 ticket);
/* The PCI device group pins the owner throughout the read. */
int nv_rs_gpu_owner_read_bar1_static_bytes(const struct nv_rs_gpu_owner *owner, u64 *bytes);
/* Set while the runtime worker is parked: it holds its GpuLease, but no runtime-PM reference. The
 * worker clears it before it drops the lease, so read it after the reference count. */
const bool *nv_rs_gpu_owner_runtime_pm_parked(struct nv_rs_gpu_owner *owner);
void nv_rs_gpu_owner_set_aer_recovering(struct nv_rs_gpu_owner *owner, bool recovering);
bool nv_rs_gpu_owner_aer_quarantine_diagnostic(struct nv_rs_gpu_owner *owner,
                                                unsigned long deadline);
bool nv_rs_gpu_owner_aer_recovering(const struct nv_rs_gpu_owner *owner);
void nv_rs_gpu_owner_set_modeset_resume_pending(struct nv_rs_gpu_owner *owner);
bool nv_rs_gpu_owner_take_modeset_resume_pending(struct nv_rs_gpu_owner *owner);
void nv_rs_gpu_owner_set_aer_drain_ok(struct nv_rs_gpu_owner *owner, bool ok);
bool nv_rs_gpu_owner_aer_drain_ok(struct nv_rs_gpu_owner *owner);
int nv_rs_runtime_park(struct nv_rs_pci *pci);
int nv_rs_runtime_park_wait(struct nv_rs_pci *pci);
void nv_rs_runtime_set_short_wait(struct nv_rs_pci *pci, bool fast, bool idle_poll);
int nv_rs_runtime_publish_ready(struct nv_rs_pci *pci);
void nv_rs_runtime_wait_stop(struct nv_rs_pci *pci);
void nv_rs_runtime_gr_reset_complete(struct nv_rs_pci *pci, int rc);
int nv_rs_runtime_request_gr_reset(struct nv_rs_pci *pci);
bool nv_rs_runtime_gr_reset_in_flight(struct nv_rs_pci *pci);
void nv_rs_runtime_hshub_get_args(struct nv_rs_pci *pci, u32 *out_cfg4);
void nv_rs_runtime_hshub_complete(struct nv_rs_pci *pci, int rc);
int nv_rs_runtime_request_hshub_update(struct nv_rs_pci *pci, u32 cfg0, u32 cfg1, u32 cfg2, u32 cfg6);
u32 nv_rs_pci_gpu_id(struct nv_rs_pci *pci);
bool nv_rs_pci_bdf(struct nv_rs_pci *pci, u16 *domain, u8 *bus, u8 *dev, u8 *func);
u32 nv_rs_vram_limit_mb(void);
size_t nv_rs_vram_limit_mb_map_copy(u8 *out, size_t cap);
u64 nv_rs_pci_dsn(struct nv_rs_pci *pci);
u32 nv_rs_p100_hbm_ndiv(void);
size_t nv_rs_p100_hbm_ndiv_map_copy(u8 *out, size_t cap);
u32 nv_rs_ga100_hbm_ndiv(void);
size_t nv_rs_ga100_hbm_ndiv_map_copy(u8 *out, size_t cap);
void nv_rs_hbm_clock_arch_log(u32 arch_id, u32 from_khz, u32 to_khz, u32 from_ndiv, u32 to_ndiv, u32 lock_us);
u32 nv_rs_force_pcie_gen(void);
size_t nv_rs_force_pcie_gen_map_copy(u8 *out, size_t cap);
u32 nv_rs_pci_upstream_max_gen(struct nv_rs_pci *pci);
int nv_rs_pci_upstream_get_target_gen(struct nv_rs_pci *pci);
int nv_rs_pci_upstream_set_target_gen(struct nv_rs_pci *pci, u32 target_gen);
int nv_rs_pci_upstream_identity(struct nv_rs_pci *pci, u64 *bdf_key_out,
                                u32 *vid_did_out, u64 *dsn_out);
int nv_rs_pci_bridge_identity_present(u32 expected_vid_did, u64 expected_dsn);
int nv_rs_pci_upstream_restore_target_gen(struct nv_rs_pci *pci, u32 target_gen,
                                          u64 expected_bdf_key,
                                          u32 expected_vid_did,
                                          u64 expected_dsn);
u32 nv_rs_gddr5x_timing_profile(void);
u32 nv_rs_gm107_cg(void);
u32 nv_rs_gm107_gddr5_profile(void);
u32 nv_rs_gp104_mclk_p0(void);
size_t nv_rs_gddr5x_timing_map_copy(u8 *out, size_t cap);
void nv_rs_gddr5x_timing_log(u32 profile, u32 from_t0, u32 to_t0, u32 from_t1, u32 to_t1);
unsigned int nv_rs_gp102_events(void);
unsigned long nv_rs_gp102_events_lock(void);
void nv_rs_gp102_events_unlock(unsigned long flags);
#endif
