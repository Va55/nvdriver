//! CLI entry point for `nvdriver-tune`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nvdriver_tune::calibrate::{
    calibrate_gpus, reconcile_and_apply, reset_profiles, run_watch_loop, LinuxBackend, TuneBackend,
};
use nvdriver_tune::gpu::{normalize_bdf, BoardPower};
use nvdriver_tune::profile::{ProfileStore, StateLock, DEFAULT_STATE_PATH};

const DEFAULT_POLICY_PATH: &str = "/etc/default/nvdriver-tune";

fn print_usage() {
    eprintln!(
        "Usage: nvdriver-tune <command> [options]\n\
         \n\
         Commands:\n\
           apply      Reconcile crash breadcrumbs and apply saved per-GPU ceilings to sysfs\n\
           calibrate  Apply saved profiles and calibrate unprofiled idle GPUs\n\
           watch      Apply saved profiles, calibrate idle GPUs, and live-ratchet on /dev/kmsg faults\n\
           status     Show discovered GPUs, live telemetry, and saved profiles\n\
           reset      Remove saved profile(s) so calibration re-runs on next idle window\n\
         \n\
         Options:\n\
           --state-file <path>  Override profile store path (default: {DEFAULT_STATE_PATH})\n\
           --gpu <bdf|id>       Filter to a single GPU (e.g. 0000:81:00.0 or dsn:...)\n\
           --force              Re-calibrate even if a GPU already has a saved profile\n\
           --dry-run            Log sysfs writes without modifying kernel parameters\n\
           -h, --help           Show this help\n\
         \n\
         Environment:\n\
           NVDRIVER_AUTO_TUNE=0 Disable automatic tuning cleanly (no-op exit 0)\n\
           NVDRIVER_TUNE_STATE  Default profile store path override"
    );
}

fn is_disabled_value(val: &str) -> bool {
    matches!(
        val.trim().trim_matches(['"', '\'']),
        "0" | "false" | "FALSE" | "no" | "NO"
    )
}

fn auto_tune_disabled_with(env_val: Option<&str>, policy_path: &Path) -> bool {
    // Treat empty or whitespace-only `NVDRIVER_AUTO_TUNE` as unset so direct CLI invocations
    // delegate to `/etc/default/nvdriver-tune` identically to `install.sh`.
    if let Some(val) = env_val {
        if !val.trim().is_empty() {
            return is_disabled_value(val);
        }
    }
    if let Ok(text) = fs::read_to_string(policy_path) {
        // Match systemd `EnvironmentFile` grammar: whole-line `#`/`;` comments only (no inline
        // comment stripping) so installer, systemd service, and direct CLI agree identically.
        let mut disabled = false;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "NVDRIVER_AUTO_TUNE" {
                    disabled = is_disabled_value(v);
                }
            }
        }
        return disabled;
    }
    false
}

fn auto_tune_disabled() -> bool {
    let env_val = env::var("NVDRIVER_AUTO_TUNE").ok();
    auto_tune_disabled_with(env_val.as_deref(), Path::new(DEFAULT_POLICY_PATH))
}

fn cmd_status(state_path: &Path) -> ExitCode {
    let backend = LinuxBackend::new(true);
    let gpus = backend.discover_gpus();
    let store = match ProfileStore::load(state_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "nvdriver-tune: failed to read {}: {e}",
                state_path.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let pmu_volt = backend.v100_pmu_volt_enabled();
    println!(
        "state_file={} v100_pmu_volt={} discovered_gpus={} stored_profiles={}",
        state_path.display(),
        pmu_volt,
        gpus.len(),
        store.profiles.len()
    );
    for gpu in &gpus {
        let hw = backend.read_hwmon(&gpu.bdf);
        let busy = backend.is_gpu_busy(gpu);
        let prof = store.profiles.get(&gpu.id);
        let status = prof.map_or("unprofiled", |p| p.status.as_str());
        let hbm_ndiv = prof.map_or(0, |p| p.hbm_ndiv);
        let gpc_ndiv = prof.map_or(0, |p| p.gpc_ndiv);
        let demotions = prof.map_or(0, |p| p.demotions);
        let (power_mw, power_source) = match hw.power {
            Some(BoardPower::Instantaneous(mw)) => (mw.to_string(), "instantaneous"),
            Some(BoardPower::LegacyUnqualified(mw)) => (mw.to_string(), "legacy_unqualified"),
            None => ("-".into(), "unavailable"),
        };
        println!(
            "{} id={} family={} dev=0x{:04x} status={} busy={} hbm_ndiv={} gpc_ndiv={} demotions={} gpc_mhz={} mem_mhz={} temp_c={} power_mw={power_mw} power_source={power_source}",
            gpu.bdf,
            gpu.id,
            gpu.family.as_str(),
            gpu.pci_device,
            status,
            busy,
            hbm_ndiv,
            gpc_ndiv,
            demotions,
            hw.gpc_clock_mhz.map_or("-".into(), |v| v.to_string()),
            hw.mem_clock_mhz.map_or("-".into(), |v| v.to_string()),
            hw.temp_c.map_or("-".into(), |v| v.to_string()),
        );
    }
    ExitCode::SUCCESS
}

fn default_state_path_from(env_val: Option<&str>) -> PathBuf {
    match env_val.filter(|s| !s.trim().is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(DEFAULT_STATE_PATH),
    }
}

fn acquire_and_load_store(
    state_path: &Path,
    dry_run: bool,
) -> Option<(Option<StateLock>, ProfileStore)> {
    let lock = if dry_run {
        None
    } else {
        match StateLock::acquire(state_path) {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("nvdriver-tune: lock failed: {e}");
                return None;
            }
        }
    };
    let store = match ProfileStore::load(state_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nvdriver-tune: load failed: {e}");
            return None;
        }
    };
    Some((lock, store))
}

fn cmd_reset(state_path: &Path, filter: Option<&str>, dry_run: bool) -> ExitCode {
    let Some((_lock, mut store)) = acquire_and_load_store(state_path, dry_run) else {
        return ExitCode::FAILURE;
    };
    let mut backend = LinuxBackend::new(dry_run);
    let persist_path = (!dry_run).then_some(state_path);
    let cleared = match reset_profiles(&mut backend, &mut store, persist_path, filter) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("nvdriver-tune: reset failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    if dry_run {
        println!(
            "nvdriver-tune [dry-run]: would clear {} profile(s) from {}",
            cleared,
            state_path.display()
        );
        return ExitCode::SUCCESS;
    }
    println!(
        "nvdriver-tune: cleared {} profile(s) from {}",
        cleared,
        state_path.display()
    );
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_usage();
        return ExitCode::from(2);
    };
    if cmd == "-h" || cmd == "--help" {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let env_state = env::var("NVDRIVER_TUNE_STATE").ok();
    let mut state_path = default_state_path_from(env_state.as_deref());
    let mut filter_gpu: Option<String> = None;
    let mut force = false;
    let mut dry_run = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--state-file" => {
                let Some(p) = args.next().filter(|s| !s.trim().is_empty()) else {
                    eprintln!("nvdriver-tune: --state-file requires a path");
                    return ExitCode::from(2);
                };
                state_path = PathBuf::from(p);
            }
            "--gpu" => {
                let Some(g) = args.next() else {
                    eprintln!("nvdriver-tune: --gpu requires a BDF or GPU ID");
                    return ExitCode::from(2);
                };
                filter_gpu = Some(normalize_bdf(&g).unwrap_or(g));
            }
            "--force" => force = true,
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("nvdriver-tune: unknown argument: {other}");
                print_usage();
                return ExitCode::from(2);
            }
        }
    }

    if auto_tune_disabled() && matches!(cmd.as_str(), "apply" | "calibrate" | "watch") {
        eprintln!("nvdriver-tune: disabled via NVDRIVER_AUTO_TUNE=0");
        return ExitCode::SUCCESS;
    }

    match cmd.as_str() {
        "status" => cmd_status(&state_path),
        "reset" => cmd_reset(&state_path, filter_gpu.as_deref(), dry_run),
        "apply" => {
            let Some((_lock, mut store)) = acquire_and_load_store(&state_path, dry_run) else {
                return ExitCode::FAILURE;
            };
            let mut backend = LinuxBackend::new(dry_run);
            let persist_path = (!dry_run).then_some(state_path.as_path());
            match reconcile_and_apply(&mut backend, &mut store, persist_path) {
                Ok(rep) => {
                    eprintln!(
                        "nvdriver-tune: applied profiles for {} GPU(s) (reconciled {} crash breadcrumb(s))",
                        rep.applied_gpus, rep.reconciled_crashes
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("nvdriver-tune: apply failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "calibrate" => {
            let Some((_lock, mut store)) = acquire_and_load_store(&state_path, dry_run) else {
                return ExitCode::FAILURE;
            };
            let mut backend = LinuxBackend::new(dry_run);
            let persist_path = (!dry_run).then_some(state_path.as_path());
            match calibrate_gpus(
                &mut backend,
                &mut store,
                persist_path,
                filter_gpu.as_deref(),
                force,
            ) {
                Ok(rep) => {
                    eprintln!(
                        "nvdriver-tune: calibrated {} GPU(s), skipped {} busy, reconciled {} crash(es)",
                        rep.calibrated_gpus, rep.skipped_busy, rep.reconciled_crashes
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("nvdriver-tune: calibrate failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "watch" => match run_watch_loop(&state_path, dry_run, filter_gpu.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("nvdriver-tune: watch failed: {e}");
                ExitCode::FAILURE
            }
        },
        other => {
            eprintln!("nvdriver-tune: unknown command: {other}");
            print_usage();
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_whitespace_env_delegates_to_saved_policy_file() {
        let policy = std::env::temp_dir().join(format!(
            "nvdriver_tune_policy_test_{}.conf",
            std::process::id()
        ));
        fs::write(&policy, "NVDRIVER_AUTO_TUNE=0\n").unwrap();

        assert!(auto_tune_disabled_with(None, &policy));
        assert!(auto_tune_disabled_with(Some(""), &policy));
        assert!(auto_tune_disabled_with(Some("   "), &policy));
        assert!(!auto_tune_disabled_with(Some("1"), &policy));
        assert!(auto_tune_disabled_with(Some("0"), &policy));

        fs::write(&policy, "NVDRIVER_AUTO_TUNE=1\n").unwrap();
        assert!(!auto_tune_disabled_with(Some(""), &policy));
        assert!(auto_tune_disabled_with(Some("false"), &policy));

        let _ = fs::remove_file(&policy);
    }

    #[test]
    fn empty_or_whitespace_state_env_falls_back_to_default() {
        let default = PathBuf::from(DEFAULT_STATE_PATH);
        assert_eq!(default_state_path_from(None), default);
        assert_eq!(default_state_path_from(Some("")), default);
        assert_eq!(default_state_path_from(Some("   \t ")), default);
        assert_eq!(
            default_state_path_from(Some("/tmp/custom-tune.state")),
            PathBuf::from("/tmp/custom-tune.state")
        );
    }
}
