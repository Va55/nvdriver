"""Exercise verbatim GV100 VOLT_RAIL status and load callers with scripted IO."""

from pathlib import Path
import re
import unittest

if __package__:
    from ._pmu_bringup_harness import BRINGUP_RS, compile_and_run, rust_function, worker_channels
else:
    from _pmu_bringup_harness import BRINGUP_RS, compile_and_run, rust_function, worker_channels

FUNCTIONS = [
    "pmu_write_copy_out",
    "pmu_send_built",
    "pmu_request_status",
    "pmu_status_record",
    "pmu_power_record",
    "runtime_pmu_power_poll_status",
    "log_card_rail",
    "cap_on_rail",
    "runtime_startup_card_rail",
    "pmu_write_group",
    "pmu_ask_vfe_vars",
    "pmu_power_read_has_no_time",
    "pmu_tick_is_short",
    "pmu_power_read_blocked",
    "publish_hwmon_power",
    "begin_hwmon_pcie_inputs",
    "publish_hwmon_pcie_inputs",
    "pmu_power_read",
    "pmu_check_input_limits",
    "pmu_has_input_limits",
    "pmu_inputs_unwatched",
    "runtime_hwmon_die_temperature",
    "runtime_hwmon_hbm_temperature",
    "runtime_hbm_temp_and_limit",
    "startup_gpc_within_power_cap",
    "board_inputs_unwatched", "seed_power_cap_gov", "pmu_upload_groups_sequence",
    "pmu_log_power_floor",
    "pmu_log_halt_icd",
    "pmu_handle_halted_cpuctl",
    "pmu_handle_if_halted",
    "take_messages",
    "runtime_take_messages",
    "pmu_stage_volt_group",
    "pmu_encode_rpc_status",
    "pmu_finish_rpc_status",
    "pmu_acquire_fixed_surface",
    "pmu_acquire_voltage_authority",
    "read_vid0_pwm_pair",
    "read_vid0_pwm_with_retry",
    "pmu_read_vid_pwm",
    "pmu_exec_boardobjgrp_rpc",
    "pmu_require_clean_reply",
    "pmu_exec_clean_rpc",
    "pmu_exec_unit_grp_rpc",
    "pmu_exec_volt_grp_rpc",
    "runtime_pmu_therm_load",
    "run_pmu_sequence",
    "pmu_fan_session_open",
    "pmu_fan_group_set",
    "pmu_fan_startup_pmu_alive",
    "runtime_pmu_fan_start",
    "pmu_fan_start_commands",
    "pmu_fan_load_on",
    "teardown_gv100_pmu_fan",
    "show_fan_in_hwmon",
    "runtime_pmu_fan_on_active",
    "publish_fan_to_rm",
    "runtime_pmu_fan_status",
    "pmu_fan_cooler_status",
    "pmu_surface_at",
    "pmu_read_claimed_surface",
    "runtime_pmu_volt_rail_status",
    "pmu_transport_unavailable",
    "pmu_volt_transport_state",
    "pmu_volt_transport_is_clean",
    "pmu_volt_transport_clean",
    "pmu_volt_transport_flags",
    "pmu_volt_entry_debt_if_usable",
    "pmu_volt_raw_status",
    "pmu_exec_volt_rpc_strict",
    "pmu_exec_volt_set_strict",
    "runtime_pmu_volt_get_live_uv_status",
    "runtime_pmu_volt_sample_verified_status",
    "pmu_volt_interval_strictly_straddles",
    "pmu_volt_record_upper_uv",
    "pmu_volt_failed_sample_ask",
    "pmu_volt_report_verified_rail",
    "pmu_volt_cached_uv_eligible",
    "retry_startup_volt",
    "runtime_startup_pmu_volt_and_pmgr",
    "runtime_rail_uv_for_ndiv",
    "waiting_volt_drop",
    "runtime_pmu_volt_ensure_for_ndiv",
    "runtime_pmu_volt_step_dir",
    "runtime_pmu_volt_step_live",
    "runtime_pmu_volt_ask",
    "runtime_pmu_volt_load",
    "runtime_pmu_volt_load_for_power",
    "pmu_stage_clk_group",
    "pmu_send_clk_group",
    "runtime_pmu_clk_load_groups",
    "pmu_read_vf_status",
    "runtime_pmu_perf_load",
    "runtime_clock_notice",
    "runtime_pmu_volt_init_and_scale",
    "runtime_pmu_volt_restore_to",
    "transport_has_failed",
    "clear_pmu_volt_if_transport_failed",
    "rail_supports_ndiv",
    "active_safety_ndiv_cap",
    "volt_ceiling_uv",
    "volt_bounds_allow",
    "volt_rollback_profile_allowed",
    "cap_ndiv_for_pmu_volt_ceiling",
    "runtime_vbios_volt_bounds",
    "compute_startup_gpc_and_volt",
    "wake_pwm_fallback_cap",
    "active_pwm_allows_retune",
    "runtime_boost_with_pwm_cap",
    "retry_pending_idle_volt_drop",
    "runtime_apply_p8_clock",
    "runtime_apply_idle_boost",
    "runtime_startup_p0_boost",
    "publish_vbios_limits_and_vf",
    "teardown_gv100_p0_and_volt",
    "teardown_gv100_p0",
    "teardown_gv100_pmu_volt",
]


def on_host_io(body: str) -> str:
    """Give code of the runtime tick the PmuIo of the host fixture, which owns its registers."""
    parts = r"PmuIo \{\s*registers: &mut \*regs,\s*(?://.*\s*)*parts: unsafe \{ &mut \*parts_ptr \},\s*\}"
    body = re.sub(parts, "&mut *io", body)
    owners = "retry_startup_volt|runtime_pmu_volt_ensure_for_ndiv|retry_pending_idle_volt_drop"
    body = re.sub(rf"((?:{owners})\(\s*)regs,", r"\1&mut *io,", body)
    failed = r"unsafe \{\s*\(\*\(\*parts_ptr\)\.persist\.as_ptr\(\)\)\s*\.transport\s*\.has_failed\(\)\s*\}"
    body = re.sub(failed, "transport_has_failed(parts_ptr)", body)
    return re.sub(r"\bregs\b", "&mut io.registers", re.sub(r"\bregs\.", "io.registers.", body))


def extract_tick(source: str) -> str:
    """The whole runtime tick, without its HBM part, which writes no GPC clock and sends nothing to the PMU."""
    head = re.search(r"^ {32}let mut on_tick = \|regs: &mut LockedGpuRegisters[^|]*\| {\n", source, re.M)[0]
    start = source.index(head) + len(head)
    body = source[start:source.index("\n" + " " * 32 + "};\n", start)]
    hbm = body.index(" " * 36 + "let hbm_activity_seen =")
    end = " " * 36 + "}\n" + " " * 36 + "#[cfg(not(nv_rs_edu_guest))]\n" + " " * 36 + "clear_pmu_volt_if_transport_failed("
    after = body.index(end, hbm)
    assert not re.search(r"gv100_p0_boost|PmuIo|parts_ptr", body[hbm:after])
    body = body[:hbm] + body[after:]
    fields = source[source.index("struct TickAux {"):]
    fields = fields[:fields.index("\n}") + 2]
    fields = re.sub(r"    (?:\w*hbm\w*|prev_ecc_\w+|known_subp_dbe|seen_instability_epoch): .*\n", "", fields)
    return (
        fields
        + "\n#[allow(unused, clippy::all)]\nfn tick(io: &mut PmuIo<'_, '_>, run: &mut Runtime) {\n"
        "let parts_ptr = io.state;\n"
        "let Runtime { p0_state, tick_aux, volt_raised: raised, boot_volt_cap, ina3221_loc } = run;\n"
        "let (mut p0_state, mut volt_raised, boot_volt_cap) = (p0_state, *raised, *boot_volt_cap);\n"
        "let (vbios_vf, override_uv, xve_id, ina3221_loc) = (None, FIXED_UV.get(), 0, *ina3221_loc);\n"
        "let nvlink_ready = NVLINK_READY.get();\n"
        "let gpu_id = nv_rs_pci_gpu_id(io.registers.pci_token());\n"
        + on_host_io(body) + "\n*raised = volt_raised;\n}"
    )


def extract_production(bringup_path: Path) -> str:
    source = bringup_path.read_text(encoding="utf-8")
    chunks = [worker_channels(source)]
    for name in dict.fromkeys((*FUNCTIONS, "pmu_send_built")):
        body = rust_function(source, name)
        body = body.replace("io.parts.fixed.surface_bytes", "io.surface.len() as u64")
        body = body.replace("crate::clock::", "clock::")
        body = body.replace("fan_cooler_words(io.registers)", "fan_cooler_words(&mut io.registers)")
        body = body.replace("runtime_hwmon_hbm_temperature(io.registers,", "runtime_hwmon_hbm_temperature(&mut io.registers,")
        body = body.replace("runtime_gv100_thermal_status(io.registers,", "runtime_gv100_thermal_status(&mut io.registers,")
        if name == "runtime_hwmon_hbm_temperature":
            body = body.replace("regs: &mut LockedGpuRegisters", "regs: &mut Reg")
        # The host fixture owns its registers. The kernel PmuIo borrows them.
        body = re.sub(r"(read_vid0_pwm_(?:pair|with_retry)\()io\.registers\)", r"\1&mut io.registers)", body)
        body = body.replace(
            "field!(io, transport).has_failed()",
            "io.state.transport.borrow().has_failed()",
        )
        for pacing in ("volt_pacing", "power_pacing"):
            body = body.replace(f"field!(io, {pacing}).due(", f"io.state.{pacing}.borrow().due(")
        body = re.sub(r"unsafe \{\s*(nv_rs_[^}]*?);\s*\};", r"\1;", body, flags=re.S)
        body = re.sub(r"unsafe \{\s*(nv_rs_[^}]*?)\s*\}", r"\1", body, flags=re.S)
        body = body.replace("parts_ptr: *mut Parts<'_>", "parts_ptr: &State")
        if name == "retry_pending_idle_volt_drop":
            body = body.replace("regs: &mut LockedGpuRegisters", "io: &mut PmuIo<'_, '_>")
            body = on_host_io(body).replace("let mut pio", "let pio").replace("&mut pio", "pio")
            body = "#[allow(unused_variables)]\n" + body
        if name.startswith("teardown_gv100_p"):
            body = body.replace("crate::gpu::", "gpu::")
            body = re.sub(r"(\(\s*)io\.registers,", r"\1&mut io.registers,", body)
            body = re.sub(r"Notes\((?:io\.registers|regs)\.pci_token\(\)\)", "Notes", body)
        if name == "retry_startup_volt":
            body = body.replace("regs: &mut LockedGpuRegisters", "io: &mut PmuIo<'_, '_>")
            body = body.replace("        regs,\n", "        io,\n")
        if name == "runtime_vbios_volt_bounds":
            body = body.replace("unsafe { (*(*parts_ptr).persist.as_ptr()).vbios_volt_bounds }",
                                "(*parts_ptr.vbios_volt_bounds.borrow())")
        if name == "compute_startup_gpc_and_volt":
            body = body.replace("pci: *mut c_void", "pci: u32")
        if name == "runtime_startup_card_rail":
            body = body.replace("*field!(io, vbios_volt_bounds)", "*io.state.vbios_volt_bounds.borrow()")
            body = body.replace("let parts_ptr: &State = io.parts;", "let parts_ptr = io.state;")
            body, n = re.subn(r"io\.registers,(\s*)parts_ptr,", r"io,\1parts_ptr,", body)
            assert n == 1
            body = body.replace("cap_on_rail(io.registers,", "cap_on_rail(&mut io.registers,")
        if name == "runtime_rail_uv_for_ndiv":
            body = body.replace("crate::gpu::", "gpu::")
        if name == "runtime_startup_pmu_volt_and_pmgr":
            body = body.replace("crate::gpu::", "gpu::").replace("nv_rs_v100_pmu_power()", "true")
        if name == "runtime_pmu_volt_ensure_for_ndiv":
            # The host fixture owns the session IO. Replace the kernel projection
            # while exercising the caller's cache and retained-voltage decisions.
            body = body.replace("regs: &mut LockedGpuRegisters", "io: &mut PmuIo<'_, '_>")
            body = body.replace("crate::gpu::", "gpu::")
            start_io = body.index("let mut pio = PmuIo {")
            end_io = body.index("\n        };", start_io) + len("\n        };")
            body = body[:start_io] + "let pio = io;" + body[end_io:]
            body = body.replace("runtime_pmu_volt_step_dir(&mut pio,", "runtime_pmu_volt_step_dir(pio,")
        chunks.append(body.replace("runtime_pmu_volt_restore_to(", "restore_to_measured_rail(")
                      .replace("runtime_pmu_volt_init_and_scale(", "init_and_scale_with_baseline("))
    start = source.index("fn pmu_unload_step(")
    start = source.index("    let mut io = PmuIo { registers, parts };\n", start)
    entry = source[source.index("\n", start):source.index("    let state =", start)]
    chunks.append("fn unload_entry(io: &mut PmuIo<'_, '_>) {" + entry + "}")
    # The whole unload. The fixture's PmuIo is borrowed, not built here.
    whole = source[start:source.index("\n}", start) + 2].split("\n", 1)[1]
    chunks.append(f"fn pmu_unload_step(io: &mut PmuIo<'_, '_>) -> Unloaded {{\n{whole}".replace("&mut io", "io"))
    start = source.index("impl fan_cooler::PmuFanIo for PmuIo")
    identity = "#[allow(unused_unsafe)]\n" + source[start:source.index("\n}", start) + 2]
    own = "unsafe { &raw const (*self.parts.persist.as_ptr()).transport }"
    chunks.append(identity.replace(own, "self.state.transport.as_ptr()"))
    assert "(&raw mut (*place).fan).write(None);" in source
    assert "(&raw mut (*place).therm_loaded).write(false);" in source
    assert "(&raw mut (*place).transport).write(pmu_fbq::Transport::default());" in source
    assert "(&raw mut (*place).volt_groups_loaded).write(None);" in source
    assert "(&raw mut (*place).clk_groups_loaded).write(false);" in source
    assert "(&raw mut (*place).perf_loaded).write(false);" in source
    # A failed fan start raises no clock and skips the runtime. Its error then takes the way of a failed CE set-up.
    for check in ("if runtime_result.is_ok() && (!hbm_verified || !fan_alive) {\n"
                  "        *runtime_result = Err(crate::bar1_bringup::RuntimeHoldError::Startup(-5));\n    }\n"
                  "    // A failed start leaves the existing teardown to restore the saved clocks.\n"
                  "    if runtime_result.is_err() {\n        return false;\n    }\n    if nvlink_ready {",
                  "let fan_alive = pmu_fan_startup_pmu_alive(io);\n"
                  "                                let ce_ready = runtime_prepare_ce_and_video(\n"
                  "                                    io,\n"
                  "                                    nvlink_ready,\n"
                  "                                    skip_nvdec,\n"
                  "                                    hbm_verified,\n"
                  "                                    fan_alive,\n"
                  "                                    runtime_result,\n"
                  "                                );",
                  "let start_gpc = if runtime_result.is_ok() { req_gpc } else { 0 };", "live_volt_uv,\n" + " " * 36 + "runtime_result.is_ok(),"):
        assert source.count(check) == 1, check
    bar1 = (bringup_path.parent / "bar1_bringup.rs").read_text(encoding="utf-8")
    gate = bar1[bar1.index("        // The first wait below lets the opener go on.\n"):]
    assert gate.index("        let startup = startup.map(") < gate.index("        let startup = startup.and_then(")
    gate = gate[:gate.index("        let startup = startup.map(")].replace("io.registers", "io")
    chunks.append(
        "fn bar1_pre_park_gate(startup: Result<(), i32>, io: &mut PmuIo<'_, '_>,\n"
        "    on_active: &dyn Fn(&mut PmuIo<'_, '_>) -> bool) -> Result<(), i32> {\n"
        + gate + "        startup\n}"
    )
    on_active_src = source[source.index("                                    let on_active = |"):]
    on_active_src = on_active_src[:on_active_src.index("                                    *runtime_result =")]
    assert "runtime_pmu_fan_on_active(&mut pio)" in on_active_src
    assert "&on_active," in source
    assert "runtime_pmu_fan_status(" not in on_active_src
    chunks.extend(re.findall(r"^const (?:START_VOLT_TRIES|TICK_PMU_US|POWER_READ_US): \w+ = \w+;$", source, re.M))
    start = source.index("struct RuntimeP0State {")
    state = source[start:source.index("\n}", start) + 2].replace("crate::gpu::", "gpu::")
    chunks.append(state)
    start = source.index("impl RuntimeP0State {")
    chunks.append(source[start:source.index("\n}", start) + 2])
    chunks.append(extract_tick(source))
    start = source.index("fn runtime_init_tick_aux(")
    startup = source[start:source.index("    let init_power_mw", start)]
    assert startup.index("runtime_hbm_startup(") < startup.index("runtime_clock_notice(io,")
    no_fan = "#[derive(Clone, Copy, Debug, PartialEq, Eq)]\nenum NoFanSession {"
    for marker in ("#[derive(Clone, Copy, Default)]\nstruct Unloaded {", "struct FanSession {", "#[derive(Clone, Copy)]\nstruct ClockNotice {", no_fan):
        start = source.index(marker)
        chunks.append(source[start:source.index("\n}", start) + 2])
    start = source.index("    if field!(io, fan).is_none() {")
    chunks.append("fn startup_end(io: &mut PmuIo<'_, '_>) {\n" + source[start:source.index("    if let Some((mask", start)] + "}")

    # The fan start in the start-up, through the shared failure assignment after power polling.
    start = source.index("    let fan_ok = runtime_pmu_fan_start(io);")
    tail = source[start:source.index("    (raised, live_volt_uv)\n}", start)].replace("unsafe { nv_rs_v100_pmu_power() }", "true")
    tail = tail.replace("unsafe { nv_rs_v100_power_balance() }", "nv_rs_v100_power_balance()")
    # The second voltage step needs the whole state of the start. `runtime_startup_pmu_volt_and_pmgr` runs it.
    tail = tail.replace("log_card_rail(io, &mut st.card, ", "log_card_rail(io, &mut None, ")
    tail, n = re.subn(r"    // A fixed voltage is.*?runtime_startup_card_rail\([^;]*\);\s*\}\n", "", tail, flags=re.S)
    assert n == 1
    chunks.append(
        "fn startup_fan(io: &mut PmuIo<'_, '_>, has_ina3221: bool, st: &mut StartP0,\n"
        "    runtime_result: &mut Result<(), crate::bar1_bringup::RuntimeHoldError>) -> Option<(u32, u16, u32)> {\n" + tail + "    power\n}"
    )

    # The made-up voltage curve of the core's tests, and the clock tables under it.
    clocks, curve = ((bringup_path.parent.parent / f"src/gpu/{name}_tests.rs").read_text(encoding="utf-8")
                     for name in ("pmu_clk_groups", "gv100_card_rail"))
    clocks = clocks[clocks.index("const C: usize"):clocks.index("const CAL:")] + clocks[clocks.index("pub fn rom("):]
    setters = "".join(
        f"pub fn {t}(b: &mut [u8], at: usize, v: {t}) {{ b[at..][..{n}].copy_from_slice(&v.to_le_bytes()) }} "
        for t, n in (("u16", 2), ("u32", 4)))
    clocks = clocks[:clocks.index("\n}", clocks.index("pub fn rom(")) + 2]
    chunks.append(f"mod clocks {{ mod set {{ {setters} }}\n{clocks} }}")
    curve = curve[curve.index("const VFE:"):curve.index("/// The curve with `speed`")].replace("fn rom(", "pub fn rom(")
    chunks.append("mod curve_rom { use super::clocks;\n" + curve + "}")

    # Reuse the core's BAR2 model to exercise real map/release/claim state.
    bar2 = (bringup_path.parent.parent / "src/gpu/pmu_bar2_tests.rs").read_text(encoding="utf-8")
    start = bar2.index("fn v100_plan(")
    chunks.append(bar2[start:bar2.index("\n}", start) + 2])
    start = bar2.index("struct Quiet {")
    end = bar2.index("\n}", bar2.index("impl Io for Quiet", start)) + 2
    chunks.append(bar2[start:end].replace("impl Io for Quiet", "impl pmu_bar2::Io for Quiet"))
    return "\n\n".join(chunks) + "\n"


class VoltRailStatusCallerTests(unittest.TestCase):
    def test_volt_rail_status_callers(self):
        production = extract_production(BRINGUP_RS)
        source = " ".join(BRINGUP_RS.read_text(encoding="utf-8").split())
        # The 1 Hz tick tries a failed voltage raise of the start again, only for a clock that needs it. Only a
        # measured raise lifts the cap of the boot rail, and the ceiling of the power limit follows it.
        self.assertIn("if is_1hz_tick && !volt_raised && p0_state.pmu_volt_loaded { let ndiv = ", source)
        self.assertIn(
            "if ndiv > boot_volt_cap && retry_startup_volt( regs, parts_ptr, (u64::from(vbios_vmin) << 32) | "
            "u64::from(vbios_vmax), (u64::from(override_uv) << 32) | u64::from(ndiv), &mut p0_state, "
            "&mut tick_aux.live_volt_uv, ) { volt_raised = true; "
            "tick_aux .power_cap_gov .follow_late_raise(boot_volt_cap); } }",
            source,
        )
        self.assertEqual(source.count("volt_raised = true;"), 1)
        # A live 0 asks for the boot clock once the driver has raised the clock, so the power cap keeps a target.
        self.assertIn(
            "let asked_new_req_gpc = gpc_lock.live_request( effective_v100_p0_gpc_ndiv(regs.pci_token(), vbios_vf), "
            "p0_state.restore.is_some(), );",
            source,
        )
        # Without the curve of the die the request is not above the VBIOS boost clock (SD-5479), and neither is a
        # clock that a lock floor, a wake or the power governor raises before the write.
        self.assertIn("let raw_new_req_gpc = asked_new_req_gpc.min(p0_state.gpc_limit);", source)
        self.assertEqual(source.count("p0_state.pmu_volt_loaded, tick_aux.live_volt_uv, p0_state.gpc_limit, );"), 3)
        self.assertIn("if st.card.is_some() { st.gpc_limit = u16::MAX; }", source)
        self.assertIn("st.max_gpc_ndiv = safe_max.min(p0_state.gpc_limit);", source)
        self.assertIn("tick_aux.last_target_gpc } .min(p0_state.gpc_limit);", source)
        self.assertIn("eff_max = eff_max.min(p0_state.gpc_limit); // A failed power read while idle", source)
        # The start-up stores the limits, and the tick gives the governor what they make of the limit.
        self.assertIn("*field!(io, input_limits) = input_limits;", source)
        # The log says which limited input nobody watches.
        self.assertIn("22, input.channel.into(), input.limit_mw, (!input.sampled).into()", source)
        check = "tick_limit_mw = pmu_check_input_limits(&mut pio, tick_limit_mw, mw);"
        # Without a reading, a board with input limits gets the floor, at the start and also while it is idle.
        start = "let start_gpc = startup_gpc_within_power_cap(io, ina3221_loc.is_some(), start_gpc);"
        self.assertIn(start, source)
        unwatched = (
            "power_not_asked = pmu_power_read_has_no_time(&mut pio); "
            "let reading = if power_not_asked { None } else { pmu_power_read(&mut pio) }; "
            "inputs_unwatched = board_inputs_unwatched(&mut pio, ina3221_loc.is_some()); "
            "let floor_holds = inputs_unwatched && effective_pl_mw != 0; "
            "// What is asked for now: while the card is idle, `last_req_gpc` is older. "
            "let req_gpc = if floor_holds { gpc_lock.live_request( "
            "effective_v100_p0_gpc_ndiv(pio.registers.pci_token(), vbios_vf), p0_state.restore.is_some(), ) } "
            "else { 0 }; "
            "pmu_log_power_floor(&mut pio, floor_holds, req_gpc); "
            "let Some(mw) = reading else { "
            "// Nor is a read that the deadline of the tick cut short, until // the next one (SD-47). "
            "power_not_asked |= field!(pio, power_pacing).is_cut(); "
            "read_failed = field!(pio, power_pacing).has_failed() && !field!(pio, power_pacing).is_cut(); "
            "return None; }; "
        )
        # Asked from the first group on, even if the transport already failed. Each runtime start begins clean.
        asked = (
            "field!(io, power_pacing).ask(); if !field!(io, transport).is_ready() "
            "|| field!(io, transport).has_failed() { log(7, 0, 0, 0); return None; } let sets ="
        )
        self.assertIn(asked, source)
        self.assertIn("(&raw mut (*place).power_floor_logged).write(false);", source)
        self.assertIn("(&raw mut (*place).power_pacing).write(Default::default());", source)
        self.assertIn(unwatched + check, source)
        init_aux = source.split("fn runtime_init_tick_aux(", 1)[1].split("struct RuntimeP0State", 1)[0]
        seed = "seed_power_cap_gov(io, ina3221_loc.is_some(), &mut aux.power_cap_gov, applied_gpc_ndiv);"
        self.assertLess(init_aux.index(".or_else(|| pmu_power_read(io))"), init_aux.index(seed))
        # A new worker resets energy, seeds it with the first reading and includes startup time.
        self.assertIn("reset_live_energy_mj(init_gpu_id);", init_aux)
        self.assertIn("EnergyAccumulator::new( init_power_ns, init_power_mw, )", init_aux)
        self.assertIn("add_live_energy_mj( gpu_id, tick_aux.energy.record_startup_interval(now), );", source)
        # A floor that was set while idle also holds for the thermal restoration in the tick of the wake.
        restore = (
            "eff_max = eff_max.min( tick_aux.power_cap_gov.ceiling(effective_pl_mw), ); "
            "st.max_gpc_ndiv = eff_max; "
        )
        self.assertEqual(source.count(restore), 1)
        # However that step is called: the cap comes first, and nothing else replaces it in between.
        step = source.split(restore)[1].split("gv100_p0_boost::thermal_tick_gv100_p0", 1)
        self.assertEqual((len(step), step[0].count("max_gpc_ndiv")), (2, 0))
        self.assertIn(
            "let unwatched_cap = inputs_unwatched .then(|| tick_aux.power_cap_gov.tick_without_reading(new_gpc)); "
            "let read_err = if power_not_asked { read_failed } else { hw_power_mw.is_none() }; "
            "let gov = &mut tick_aux.power_cap_gov; let power_cap = if !power_capping { "
            "if effective_pl_mw != 0 && unwatched_cap.is_none() && read_err { "
            "gov.skip_read_with_work(effective_pl_mw, new_gpc, true, 0); } u16::MAX } "
            "else if let Some(cap) = unwatched_cap { cap } "
            "else if power_not_asked { // Not read: the cap stays, unless the last read failed. "
            "gov.skip_read_with_work(effective_pl_mw, new_gpc, read_failed, work_us) } "
            "else { gov.tick_with_work(tick_limit_mw, new_gpc, hw_power_mw, work_us) };",
            source,
        )
        # The governor sets the pace, and a change of it reaches the wait of the worker.
        self.assertIn("let fast = power_capping && tick_aux.power_cap_gov.wants_fast_tick();", source)
        self.assertIn("let pace_changed = tick_aux.tick_pace.set_fast(fast);", source)
        self.assertIn("if pace_changed || idle_poll != poll_idle_next {", source)
        self.assertIn("nv_rs_runtime_set_short_wait(regs.pci_token(), fast, poll_idle_next)", source)
        self.assertLess(
            source.index("let mut work_us = tick_aux.busy_watch.work_us_since_last(regs);"),
            source.index("if is_1hz_tick || lock_changed || wake_now {"),
        )
        self.assertEqual((source.count("work_us = work_us.saturating_add(tick_aux.busy_watch.reset_hw_idle_counters(regs));"), source.count("pmu_pmgr::reset_hw_idle_counters")), (2, 0))
        harness = Path(__file__).with_suffix(".rs").read_text(encoding="utf-8")
        for cases in ("test_gv100_fan_hwmon.rs", "test_gv100_telemetry_provenance.rs"):
            harness += "\n" + Path(__file__).with_name(cases).read_text(encoding="utf-8")
        compile_and_run(
            harness.replace("/* PRODUCTION */", production),
            "volt_rail_status",
            test_args=("--test-threads=1",),
        )

    def test_fan_parameter_default_and_step_names(self):
        owner = (Path(__file__).parents[2] / "kernel-open/nvidia/gpu_owner.c").read_text(encoding="utf-8")
        self.assertIn("static bool v100_fan_control = true;\nmodule_param(v100_fan_control, bool, 0444);", owner)
        steps = owner[owner.index("void nv_rs_fan_start_log("):].split("steps[] = {", 1)[1].split("}", 1)[0]
        names = "v100_fan_control=0|no VBIOS tables|unknown fan tables|THERM groups|cooler group|policy group|FAN_LOAD"
        self.assertEqual(re.findall(r'"(.*?)"', steps), names.split("|"))

    def test_hwmon_channel_abi(self):
        header = (BRINGUP_RS.parents[3] / "kernel-open/nvidia/hwmon_adapter.h").read_text()
        channels = header.split("enum nv_rs_hwmon_worker_channel {")[1].split("};")[0]
        names = re.findall(r"NV_RS_HWMON_WORKER_(\w+),", channels)
        rust = worker_channels(BRINGUP_RS.read_text()).split("enum HwmonChannel {")[1].split("}")[0]
        self.assertEqual([name.replace("_", "").lower() for name in names],
                         [name.strip().lower() for name in rust.split(",") if name.strip()] + ["count"])

    def test_hwmon_fan_bits(self):
        header = (Path(__file__).parents[2] / "kernel-open/nvidia/hwmon_adapter.h").read_text(encoding="utf-8")
        self.assertRegex(header, r"FAN_VALID_PWM +\(1u << 0\)\n#define NV_RS_HWMON_FAN_VALID_RPM +\(1u << 1\)")
        self.assertIn("const PWM_AND_RPM: u32 = 1 << 0 | 1 << 1;", BRINGUP_RS.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
