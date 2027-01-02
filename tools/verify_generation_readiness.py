#!/usr/bin/env python3
"""End-to-end synthetic generation-readiness regression. No physical GPU I/O."""
import argparse
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile

import generation_integration as generation

ROOT = Path(__file__).resolve().parents[1]

RUST = r'''
use std::num::NonZeroU64;
use nv_rs_abi::NvStatus;
use nv_rs_core::{
    gpu::{
        bringup::ExecutedStatus,
        capability_contract::{Activation, Capability, Qualification},
        chip_arch::{ArchFamily, BootId, primary_classes},
        display::{DisplayLayout, DisplayProfile, MediaEngineProfile, MediaLayout},
        gsp_image::{FirmwareContainer, FirmwareFiles, GspFwRelease},
        multi_gpu::{nvlink_protocol_line_rate_mbps, nvlink_uvm_type},
        nvlink::{NvlinkProfile, NvlinkVersion, encode_caps, CAPS_PARAMS_BYTES},
        class_list_gmc::{admitted_class_db, class_list, local_class_db, Eng, Engines, ReportedEngine, LOCAL_CLASS_CHIPS},
        component_manifest::{BindError, BoundPlan, Candidate, DeviceScope, Firmware, Implementation, Manifest, Policy},
        engine_set::{Binding, Bodies, Callback, Class, Construction, Dispatcher, EngineSet, List, Order, Slot},
        gv100::load::access::PciAddress,
    },
    mmu::vram::{VramSizing, read_vram_bytes},
    profile::{ChipClasses, PROFILES},
    uvm::interface_abi::{UvmClassProfile, UvmLinkType},
};
include!("contracts.rs");

#[derive(Default)]
struct Context { selected: u32, callbacks: usize }
const ALL_REUSED: u32 = 0b111111;
type Provider = fn(&mut Context);

struct Evidence(bool);
impl Engines for Evidence {
    fn in_fifo(&self, _: u32) -> bool { false }
    fn in_caps(&self, t: u32) -> bool { t == 80 && self.0 }
}

#[derive(Default)]
struct SimulatedBodies { calls: Vec<Callback> }
impl Bodies for SimulatedBodies {
    fn call(&mut self, callback: &Callback, _: u32) -> Result<ExecutedStatus, NvStatus> {
        self.calls.push(*callback);
        Ok(ExecutedStatus::completed(NvStatus::OK))
    }
    fn is_present(&mut self, _: &Callback) -> Result<bool, NvStatus> { Err(NvStatus::NOT_SUPPORTED) }
    fn gpu_slot_128(&mut self, _: u32) -> Result<bool, NvStatus> { Ok(true) }
}
fn memory(ctx: &mut Context) {
    let mut reads = Vec::new();
    let size = read_vram_bytes(VramSizing::FbSizeMbWithGa100Fallback, |r| {
        reads.push(r);
        (r == 0x1183a4).then_some(4096)
    });
    assert_eq!(size, Some(4u64 << 30));
    assert_eq!(reads, [0x1183a4]);
    ctx.selected |= 1;
}
fn firmware(ctx: &mut Context) {
    let f = FirmwareFiles::for_container(FirmwareContainer::Ga10x, GspFwRelease::V620_73_04);
    assert_eq!(f.image, "nvidia/620.73.04/gsp_ga10x.bin");
    assert_eq!(f.image_cstr.last(), Some(&0));
    assert_eq!(f.ucodes_cstr, Some(&b"nvidia/620.73.04/ucodes_ga10x.bin\0"[..]));
    ctx.selected |= 2;
}
fn compute(ctx: &mut Context) {
    let p = UvmClassProfile::from_primary(primary_classes(ArchFamily::Ada, 2), None, 1);
    assert_eq!(p.as_tuple(), (0xc56f, 0xc7b5, 0xc9c0, 1));
    ctx.selected |= 4;
}
fn display(ctx: &mut Context) {
    // The representative family labels here belong to the existing
    // metadata fixtures, not to the prospective device's BootId.
    let p = DisplayProfile::for_layout(ArchFamily::Ampere, DisplayLayout::NvC670);
    assert_eq!(p.disp_class, 0xc670);
    assert_eq!(p.max_windows, 8);
    ctx.selected |= 8;
}
fn media(ctx: &mut Context) {
    let p = MediaEngineProfile::for_layout(ArchFamily::Turing, MediaLayout::Tu10x);
    assert_eq!(p.nvdec_class, 0xc4b0);
    assert_eq!(p.nvenc_class, Some(0xc4b7));
    ctx.selected |= 16;
}
fn interconnect(ctx: &mut Context) {
    let p = NvlinkProfile::for_protocol(NvlinkVersion::V3_1, 3, false).unwrap();
    assert_eq!(nvlink_uvm_type(p.version), UvmLinkType::NvLink3);
    assert_eq!(nvlink_protocol_line_rate_mbps(p.version, 3), 75_000);
    let mut out = [0; CAPS_PARAMS_BYTES];
    assert_eq!(encode_caps(p, 0, 0, &mut out), NvStatus::OK);
    assert_eq!(&out[8..], &[0; CAPS_PARAMS_BYTES - 8]);
    ctx.selected |= 32;
}
fn extension(ctx: &mut Context) {
    assert_eq!(ctx.selected, ALL_REUSED);
    static ROWS: [(u32, Eng); 2] = [(0xf001, Eng::Gpu), (0xf002, Eng::Reported(ReportedEngine::Caps(80)))];
    let identity = BootId::decode(0, TARGET_BOOT42);
    let rows = [ChipClasses { name: "synthetic", chip_id: identity.chip_id, classes: &ROWS }];
    assert!(admitted_class_db(&rows, LOCAL_CLASS_CHIPS, identity.architecture, identity.implementation).is_none());
    // Test-only explicit admission, never a production permission update.
    let db = admitted_class_db(&rows, &[identity.chip_id], identity.architecture, identity.implementation).unwrap();
    let mut out = [0; 2];
    assert_eq!(class_list(db, &Evidence(false), &mut out), Ok(1));
    assert_eq!(class_list(db, &Evidence(true), &mut out), Ok(2));
    assert_eq!(out, [0xf001, 0xf002]);

    let id = 0x00ff_ffff;
    let mut stage = [None; 14];
    for slot in [Slot::PreInitLocked, Slot::Load, Slot::Unload, Slot::StateDestroy] {
        stage[slot.index()] = Some(Binding { wrapper: 0xff00_0001, body: id, hal_slot: 0 });
    }
    let classes = [Class { class_id: id, name: "synthetic", gpu_offset: 0, fields: 1, early: false, gv100_instances: 0, stage }];
    let mut set = EngineSet::build(&[Order { class_id: id, flags: 15 }], |_| 1, |_| Construction::Constructed).unwrap();
    let mut bodies = SimulatedBodies::default();
    let mut d = Dispatcher::with_classes(&mut set, &mut bodies, &classes).unwrap();
    for (list, slot) in [(List::Init, Slot::PreInitLocked), (List::Load, Slot::Load), (List::Unload, Slot::Unload), (List::Destroy, Slot::StateDestroy)] {
        let descriptors = d.set.list(list).to_vec();
        for descriptor in descriptors {
            assert_eq!(d.stage(descriptor, slot, 0), Ok(ExecutedStatus::completed(NvStatus::OK)));
        }
    }
    assert_eq!(d.bodies.calls.len(), 4);
    ctx.callbacks = d.bodies.calls.len();
}

fn main() {
    let scope = DeviceScope {
        pci: PciAddress { domain: 0, bus: 1, slot: 1, function: 0 },
        generation: NonZeroU64::new(1).unwrap(),
        chip: BootId::decode(0, TARGET_BOOT42),
        product: 0xffff, subsystem_vendor: 0xffff, subsystem_device: 0xffff,
        firmware: Firmware::VerifiedNoFirmware,
        topology_digest: [1; 32], board_limits_digest: [2; 32],
    };
    assert_eq!(CONTRACTS.len(), 7);
    let candidates = CONTRACTS.iter().map(|c| Candidate {
        scope, contract: *c,
        capability: Capability::Compatible { activation: Activation::Disabled, qualification: Qualification::Offline },
    }).collect::<Vec<_>>();
    let m = Manifest::new(scope, &candidates).unwrap();
    let memory_provider: Provider = memory;
    let extension_provider: Provider = extension;
    let firmware_provider: Provider = firmware;
    let compute_provider: Provider = compute;
    let display_provider: Provider = display;
    let media_provider: Provider = media;
    let interconnect_provider: Provider = interconnect;
    let providers = ORDER.iter().map(|r| Implementation {
        scope, requirement: *r,
        provider: match r.component.kind {
            ComponentKind::Memory => &memory_provider,
            ComponentKind::Firmware => &firmware_provider,
            ComponentKind::Compute => &compute_provider,
            ComponentKind::Display => &display_provider,
            ComponentKind::Media => &media_provider,
            ComponentKind::Interconnect => &interconnect_provider,
            ComponentKind::Extension { namespace: 1, kind: 42 } => &extension_provider,
            _ => panic!("unexpected synthetic contract"),
        }
    }).collect::<Vec<_>>();
    let b = BoundPlan::new(&m, scope, ORDER, ORDER, Policy::CompatibilityOnly, &providers).unwrap();
    let mut ctx = Context::default();
    for r in b.order(scope).unwrap() { b.provider(scope, *r).unwrap()(&mut ctx); }
    assert_eq!(ctx.callbacks, 4);
    assert_eq!(ctx.selected, ALL_REUSED);
    let stale = DeviceScope { generation: NonZeroU64::new(2).unwrap(), ..scope };
    assert_eq!(b.provider(stale, ORDER[0]), Err(BindError::ForeignScope));
    assert!(BoundPlan::new(&m, scope, ORDER, ORDER, Policy::PhysicallyQualified, &providers).is_err());

    let mut baseline_cases = 0;
    for p in PROFILES {
        for a in 0..64u32 {
            for i in 0..16u32 {
                // Keep the baseline independent of LOCAL_CLASS_CHIPS. Only the
                // five reviewed Turing chips join the Ada and Blackwell routes.
                let chip = (a << 4) | i;
                let turing = matches!(chip, 0x162 | 0x164 | 0x166 | 0x167 | 0x168);
                let expected = if turing || matches!(a, 0x19 | 0x1b) {
                    p.class_db.iter().find(|r| r.chip_id == chip).map(|r| r.classes)
                } else { None };
                assert_eq!(local_class_db(p, a << 4, i), expected, "profile {}, chip {chip:#x}", p.version);
                baseline_cases += 1;
            }
        }
    }
    println!("generated contracts={}, reused subsystem selectors={}, simulated lifecycle callbacks={}, unchanged historical route selections={}", CONTRACTS.len(), ctx.selected.count_ones(), ctx.callbacks, baseline_cases);
}
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="emit measured synthetic integration evidence")
    args = parser.parse_args()
    try:
        verify(args)
    except subprocess.TimeoutExpired as exc:
        parser.error(str(exc))


def verify(args):
    root = ROOT
    base = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=root, text=True, timeout=60
    ).strip()
    plan = generation.create(root, base, "17:2", "3f:1")
    target = Path(os.environ.get("CARGO_TARGET_DIR", str(root / "target"))).resolve()
    target.mkdir(parents=True, exist_ok=True)
    # Observation file must be repo-relative; keep it in an ignored worktree directory.
    (root / "target").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="generation-readiness-", dir=root / "target") as tmp:
        p = Path(tmp)
        db = p / "class-db.json"
        db.write_text(json.dumps({"source_version": "synthetic-fixture",
            "chips": {"GA102": [["OLD", 1, "ENG_GPU", None]], "FX101": [["OLD", 1, "ENG_GPU", None], ["NEW", 2, "ENG_SYNTHETIC", 0]]},
            "chip_ids": {"GA102": 0x172, "FX101": 0x3f1},
            "unknown_engine_kinds": [["FX101", "ENG_SYNTHETIC"]]}))
        plan = generation.observe(root, plan, db)
        if generation.check(root, plan)["decisions"]["unknown"] != 11:
            raise RuntimeError("observation unexpectedly promoted unknown components")
        ref = plan["class_observation"]["evidence"]
        reused = ("memory", "firmware", "compute", "display", "media", "interconnect")
        for c in plan["components"]:
            if c["kind"] in reused:
                c.update(decision="reuse", interface=[1, 0], reference_interface=[1, 0],
                         evidence=[ref], note="Synthetic provider reuse, not physical evidence")
            else:
                c.update(decision="absent", evidence=[ref], note="Not part of this deliberately minimal synthetic fixture")
        plan["components"].append(dict(kind="extension:1:42", instance=0, decision="new",
             interface=[1, 0], evidence=[ref], note="Synthetic provider, not real engine semantics",
             requires=[dict(kind=kind, instance=0, interface=[1, 0]) for kind in reused]))
        rendered = generation.render(root, plan)
        # Keep the measurement scoped to these actual input and generated
        # files, not a hypothetical implementation of a real future GPU.
        (p / "plan.json").write_text(json.dumps(plan, indent=2, sort_keys=True) + "\n")
        (p / "src").mkdir()
        (p / "src/contracts.rs").write_text(rendered)
        (p / "src/main.rs").write_text(RUST)
        (p / "Cargo.toml").write_text(
            '[package]\nname = "nvdriver-generation-readiness"\nversion = "0.0.0"\nedition = "2024"\n'
            '[dependencies]\nnv-rs-core = { path = ' + json.dumps(str(root / "src/nvidia")) + ' }\n'
            'nv-rs-abi = { path = ' + json.dumps(str(root / "src/common/abi")) + ' }\n[workspace]\n')
        result = generation.run_cargo(
            [os.environ.get("CARGO", "cargo"), "run", "--quiet", "--offline",
             "--manifest-path", str(p / "Cargo.toml")],
            cwd=root,
            env=dict(os.environ, CARGO_TARGET_DIR=str(target)),
        )  # cargo's errors stay on stderr
        output = result.stdout.strip()
        observed = re.fullmatch(
            r"generated contracts=(\d+), reused subsystem selectors=(\d+), simulated lifecycle callbacks=(\d+), unchanged historical route selections=(\d+)",
            output)
        if observed is None:
            raise RuntimeError("missing measured Rust fixture counters")
        contracts, selectors, callbacks, baseline = map(int, observed.groups())
        files = {}
        for name, role in (
            ("class-db.json", "synthetic input"),
            ("plan.json", "reviewed synthetic plan"),
            ("src/main.rs", "authored Rust test harness"),
            ("Cargo.toml", "test build scaffold"),
            ("src/contracts.rs", "generated Rust contracts"),
        ):
            data = (p / name).read_bytes()
            files[name] = {"role": role, "lines": len(data.splitlines()),
                           "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
        report = {
            "schema": 1, "candidate_commit": base,
            "generated_contracts": contracts,
            "executed_reused_selectors": selectors,
            "simulated_lifecycle_callbacks": callbacks,
            "unchanged_historical_routes": baseline,
            "plan_decisions": generation.check(root, plan)["decisions"],
            "files": files,
            "generated_rust_files": 1,
            "generated_rust_lines": files["src/contracts.rs"]["lines"],
            "production_subsystem_edits_for_fixture": 0,
            "physical_support_asserted": False,
            "real_generation_effort_reduction_measured": False,
            "scope": "Synthetic integration harness only; no counterfactual or real-silicon engineering savings measured.",
        }
        if args.json:
            print(json.dumps(report, indent=2, sort_keys=True))
        else:
            print(output)
            print("source_sha256=" + files["src/contracts.rs"]["sha256"])
            print("Scope: synthetic generated-provider integration only; no physical support asserted.")


if __name__ == "__main__":
    main()
