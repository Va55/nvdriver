use super::*;
use crate::gpu::chip_arch::BootId;

#[test]
fn profiles_are_ordered_and_selectable() {
    assert!(!PROFILES.is_empty());
    for pair in PROFILES.windows(2) {
        assert!(
            pair[0].version < pair[1].version || pair[0].version.len() < pair[1].version.len(),
            "{} before {}",
            pair[0].version,
            pair[1].version
        );
    }
    assert_eq!(request(b"580"), Request::R580);
    assert_eq!(request(b""), Request::R580);
    assert_eq!(request(b"auto\n"), Request::Auto);
    assert_eq!(request(b"615.71.09"), Request::Profile(0));
    assert_eq!(request(b"615"), Request::Profile(0));
    assert_eq!(request(b"61"), Request::Unknown);
    assert_eq!(request(b"999.1.2"), Request::Unknown);
    set_thread_override(Some(None));
    assert!(active().is_none());
    set_thread_override(Some(Some(PROFILES[0])));
    assert_eq!(active().map(|p| p.version), Some("615.71.09"));
    set_thread_override(None);
}

#[test]
fn every_profile_is_consistent() {
    for p in PROFILES {
        assert_eq!(&p.version_z[..p.version.len()], p.version.as_bytes());
        assert_eq!(p.version_z.last(), Some(&0));
        assert_eq!(p.identity.driver_version, p.version.as_bytes());
        assert!(p.firmware.tu10x.gsp.ends_with(b"/gsp_tu10x.bin\0"));
        assert!(p.firmware.tu10x.ucodes.ends_with(b"/ucodes_tu10x.bin\0"));
        assert!(p.firmware.ga10x.gsp.ends_with(b"/gsp_ga10x.bin\0"));
        assert!(p.firmware.ga10x.ucodes.ends_with(b"/ucodes_ga10x.bin\0"));
        // GB20x boot files: both of the release's own, or neither
        if p.firmware.gsp_fmc_gb20x.is_empty() {
            assert!(p.firmware.gsp_bootloader_gb20x.is_empty(), "{}", p.version);
        } else {
            let name =
                |file| std::format!("nvidia/gb202/gsp/{file}-{}.bin\0", p.version).into_bytes();
            assert_eq!(p.firmware.gsp_fmc_gb20x, name("fmc"));
            assert_eq!(p.firmware.gsp_bootloader_gb20x, name("bootloader"));
        }
        // the tables are sorted by (class, id) and the resource list names each class once
        for pair in p.tables.methods.windows(2) {
            assert!((pair[0].class, pair[0].id) < (pair[1].class, pair[1].id));
        }
        for (i, r) in p.tables.resources.iter().enumerate() {
            assert!(p.tables.resources[..i].iter().all(|q| q.class != r.class));
        }
        let l = &p.layout;
        assert!(l.rm.channel_alloc.user_end <= l.rm.channel_alloc.bytes);
        assert!(l.rm.gr_get_info_v2_route < l.rm.gr_get_info_v2_bytes);
        assert!(l.queue.element_size_min <= l.queue.element_size_max);
        assert!(!p.class_db.is_empty());
        assert!(p.uvm.routes.iter().all(|r| r.status + 4 <= r.size));
        assert!(p.major() >= 615, "{}", p.version);
        assert_eq!(p.open_items, 0, "{}", p.version);
    }
}

/// The compiled-in profile for a release, through the `ga10x_gsp_rm` request parser.
fn profile_of(version: &str) -> &'static DriverProfile {
    match request(version.as_bytes()) {
        Request::Profile(i) => PROFILES[i],
        other => panic!("{version}: {other:?}"),
    }
}

/// The 615.71.09 profile carries exactly the values the 615 port had as hand-checked constants before the profiles
/// (oracle-checked then by `tools/oracle_gsp_615.py`; now extracted by `tools/gmc_facts.py`).
#[test]
fn the_615_profile_equals_the_former_constants() {
    let p = profile_of("615.71.09");
    let l = &p.layout;
    assert_eq!(
        (
            l.queue.element_hdr_bytes,
            l.queue.element_size_min,
            l.queue.element_size_max,
            l.queue.header_align,
            l.queue.element_align,
            l.queue.command_queue_bytes,
            l.queue.status_queue_bytes
        ),
        (0x18, 4096, 0x1_0000, 4, 12, 0x4_0000, 0x4_0000)
    );
    let a = &l.rm_args;
    assert_eq!(
        [
            a.bytes,
            a.magic,
            a.size,
            a.flags,
            a.mq_flags,
            a.mq_shared_mem_pa,
            a.mq_cmd_queue_offset,
            a.mq_stat_queue_offset,
            a.mq_element_hdr_size,
            a.mq_element_size_min,
            a.mq_element_size_max,
            a.mq_header_align,
            a.mq_element_align,
            a.mq_pte_count,
            a.sr_init,
            a.gpu_instance,
            a.profiler,
            a.sysmem_heap,
            a.rm_state_monitor,
            a.bindata,
            a.vbios_override
        ],
        [184, 0, 4, 8, 16, 24, 32, 40, 48, 52, 56, 60, 64, 68, 80, 100, 104, 120, 136, 152, 168]
    );
    assert_eq!(
        (
            a.magic_value,
            a.flag_in_pm_transition,
            a.flag_stack_in_dmem,
            a.mq_flag_encryption
        ),
        (0x2050_5347, 1, 2, 1)
    );
    let g = &l.gmc;
    assert_eq!(
        [
            g.max_rpc_size,
            g.gsp_init_max_response,
            g.err_invalid_command_id,
            g.err_request_size_too_large,
            g.err_request_size_too_small,
            g.err_max_response_size_too_small,
            g.err_internal_rm_error
        ],
        [0x10000 - 0x18, 48 * 1024, 0x92, 0x93, 0x94, 0x95, 0x9e]
    );
    let h = &l.hs;
    assert_eq!(
        [
            h.bytes,
            h.imem_phys_addr,
            h.dmem_phys_addr,
            h.ucode_imem_va,
            h.ucode_imem_pa,
            h.ucode_imem_size,
            h.ucode_dmem_va,
            h.ucode_dmem_pa,
            h.ucode_dmem_size,
            h.hs_sig_dmem_addr,
            h.engine_id_mask,
            h.ucode_id,
            h.dmem_va_invalid
        ],
        [80, 0, 8, 32, 36, 40, 44, 48, 52, 56, 60, 64, 0xffff_ffff]
    );
    let r = &l.rm;
    assert_eq!(
        [
            r.kgr_get_info_bytes,
            r.gr_info_index_max_subcontext_count,
            r.device_info_table_bytes,
            r.device_info_entries,
            r.device_info_entry_bytes,
            r.engine_info_type_rm_engine_type,
            r.engine_info_type_runlist,
            r.gr_get_info_v2_bytes,
            r.gr_get_info_v2_route,
            r.gr_info_max_size,
            r.channel_group_alloc_bytes
        ],
        [4032, 0x2c, 3340, 12, 104, 2, 3, 528, 512, 63, 28]
    );
    let c = &r.channel_alloc;
    assert_eq!(
        [
            c.bytes,
            c.user_end,
            c.h_userd_memory,
            c.userd_offset,
            c.engine_type,
            c.cid,
            c.sub_device_id,
            c.instance_mem,
            c.userd_mem,
            c.ramfc_mem,
            c.mthdbuf_mem,
            c.h_phys_channel_group,
            c.internal_flags,
            c.error_notifier_mem,
            c.process_id
        ],
        [
            0x178, 0x98, 0x24, 0x48, 0x88, 0x8c, 0x90, 0x98, 0xb0, 0xc8, 0xe0, 0xf8, 0xfc, 0x100,
            0x130
        ]
    );
    let u = &p.rusd;
    assert_eq!(
        [
            u.shared_data_bytes,
            u.cmd_init,
            u.cmd_set_data_poll,
            u.cmd_get_supported_features,
            u.poll_interval_default_ms,
            u.poll_interval_tesla_ms,
            u.poll_interval_min_ms
        ],
        [3184, 0x2080_0afe, 0x2080_0aff, 0x2080_01ea, 500, 100, 100]
    );
    assert_eq!(p.defaults.imex_channel_count, 2048);
    assert_eq!(p.driver_changelist, 38_888_698);
    assert_eq!(
        p.identity,
        crate::rmapi::abi::Identity {
            driver_version: b"615.71.09",
            driver_version_z: b"615.71.09\0",
            version: b"rel/gpu_drv/r615/r616_69-202",
            version_z: b"rel/gpu_drv/r615/r616_69-202\0",
            branch: b"r616_69",
            title: b"Private r616_69 rel/gpu_drv/r615/r616_69-202 unknown",
            title_z: b"Private r616_69 rel/gpu_drv/r615/r616_69-202 unknown\0",
            changelist: 0,
            official_changelist: 0x0251_64fa,
        }
    );
    assert_eq!(p.firmware.ga10x.gsp, b"nvidia/615.71.09/gsp_ga10x.bin\0");
    assert_eq!(
        p.firmware.ga10x.ucodes,
        b"nvidia/615.71.09/ucodes_ga10x.bin\0"
    );
    assert_eq!(p.firmware.tu10x.gsp, b"nvidia/615.71.09/gsp_tu10x.bin\0");
    assert_eq!(
        p.firmware.tu10x.ucodes,
        b"nvidia/615.71.09/ucodes_tu10x.bin\0"
    );
    let tu = p
        .firmware
        .for_container(crate::gpu::gsp_image::FirmwareContainer::Tu10x);
    assert_eq!(tu.gsp, p.firmware.tu10x.gsp);
    assert!(p.firmware.gsp_fmc_gb20x.is_empty());
    assert!(p.firmware.gsp_bootloader_gb20x.is_empty());
    // Content match: 615 → Bundled580_178_04; 620.73/620.85/621.73 → Bundled580_196_07.
    use crate::profile::BooterSet;
    let booters = |v: &str| profile_of(v).firmware.tu_booters;
    assert_eq!(booters("615.71.09"), Some(BooterSet::Bundled580_178_04));
    assert_eq!(booters("620.73.04"), Some(BooterSet::Bundled580_196_07));
    assert_eq!(booters("620.85.02"), Some(BooterSet::Bundled580_196_07));
    assert_eq!(booters("621.73.03"), Some(BooterSet::Bundled580_196_07));
}

/// What a Turing boot under a GMCAPI profile loads (ga10x_gsp.rs `init`, `gsp_rm_load_gmc`): `tu_booters` names the
/// bundled set the profile's Booters equal (615: 580.178.04; 620.73/620.85/621.73: 580.196.07, no per-release
/// `ucode/` copy), so Booters are those bundled TU102/TU116 ones, and GSP-RM comes from the profile's tu10x container.
#[test]
fn turing_boot_uses_bundled_booters_and_tu10x_container() {
    use crate::gpu::gsp_boot::GspFirmwareChipFamily as F;
    use crate::gpu::gsp_image::GspFwRelease;
    use crate::gpu::gsp_ucode as u;
    use crate::gpu::wpr_blob::tests::sha256;
    use crate::profile::BooterSet;
    use std::format;
    // (release, BooterSet, TU102 and TU116 Load and Unload SHA-256 prefixes, whether the release has a GspFwRelease
    // of its own)
    let table = [
        (
            "615.71.09",
            BooterSet::Bundled580_178_04,
            ["7bb181f544a94229", "5c7f1aa37d045cc2"],
            ["9bd01804b4b91d92", "bf4a2b778722dde5"],
            false,
        ),
        (
            "620.73.04",
            BooterSet::Bundled580_196_07,
            ["e82757eb138b502c", "9082a45aab532e1b"],
            ["3207573d8ee71358", "4ff30d561eae45ce"],
            true,
        ),
    ];
    for (version, set, [load_sha, unload_sha], tu116_sha, own_release) in table {
        let p = profile_of(version);
        assert_eq!(p.firmware.tu_booters, Some(set), "{version}");
        let release = set.gsp_fw_release();
        assert_eq!(
            GspFwRelease::from_version_bytes(p.version.as_bytes()).is_some(),
            own_release,
            "{version}"
        );
        let (l, unload) = u::booters_for(F::Tu10x, release).unwrap();
        assert_eq!(
            &sha256(l)[..16],
            load_sha,
            "{version} must pick {set:?} TU102 Load"
        );
        assert_eq!(
            &sha256(unload)[..16],
            unload_sha,
            "{version} must pick {set:?} TU102 Unload"
        );
        let (l116, unload116) = u::booters_for(F::Tu11x, release).unwrap();
        assert_eq!(
            [&sha256(l116)[..16], &sha256(unload116)[..16]],
            tu116_sha,
            "{version} must pick {set:?} TU116 Load and Unload"
        );
        if set == BooterSet::Bundled580_178_04 {
            assert_eq!((l, unload), (u::BOOTER_LOAD_TU102, u::BOOTER_UNLOAD_TU102));
            assert_eq!(
                (l116, unload116),
                (u::BOOTER_LOAD_TU116, u::BOOTER_UNLOAD_TU116)
            );
        }
        assert_eq!(
            p.firmware.tu10x.gsp,
            format!("nvidia/{version}/gsp_tu10x.bin\0").as_bytes()
        );
        assert_eq!(
            p.firmware.tu10x.ucodes,
            format!("nvidia/{version}/ucodes_tu10x.bin\0").as_bytes()
        );
    }
}

/// A profile that does not [`DriverProfile::boots`] a family is refused (same rule as ga10x_gsp.rs `init`).
#[test]
fn turing_refused_when_no_bundled_booters_match() {
    use crate::gpu::gsp_boot::GspFirmwareChipFamily as F;
    use crate::profile::{BooterSet, Firmware, FirmwareSet};

    let set = |booters: Option<BooterSet>| Firmware {
        tu10x: FirmwareSet {
            gsp: b"\0",
            ucodes: b"\0",
        },
        ga10x: FirmwareSet {
            gsp: b"\0",
            ucodes: b"\0",
        },
        gsp_fmc_gb20x: b"",
        gsp_bootloader_gb20x: b"",
        tu_booters: booters,
    };
    assert!(!set(None).admits(F::Tu10x));
    assert!(!set(None).admits(F::Tu11x));
    assert!(set(Some(BooterSet::Bundled580_178_04)).admits(F::Tu10x));
    assert!(set(Some(BooterSet::Bundled580_178_04)).admits(F::Tu11x));
    assert!(set(None).admits(F::Ad10x));
    assert!(!set(None).admits(F::Ga10x));
    assert!(profile_of("620.73.04").boots(&TU104));
}

/// `PMC_BOOT_42` of a TU104, a GB202 and a GR100 (architecture `0x16`/`0x1b`/`0x1c`, implementation 4/2/0).
const TU104: BootId = BootId::decode(0, 0x164 << 20);
const GB202: BootId = BootId::decode(0, 0x1b2 << 20);
const GR100: BootId = BootId::decode(0, 0x1c0 << 20);

/// `modinfo -F nv_rs_profile_chips`, by which the desktop scripts refuse a GPU before they stop the desktop, says of
/// each profile what [`DriverProfile::boots`] does at first open.
#[test]
fn the_stated_chips_are_the_ones_each_profile_boots() {
    let header = include_str!("../../../kernel-open/nvidia/nv-rs-profiles.h");
    let (_, line) = header.split_once("NV_RS_PROFILE_CHIPS \"").unwrap();
    let stated = line.split('"').next().unwrap();
    let ad102 = BootId::decode(0, 0x192 << 20);
    let profiles = crate::profile::PROFILES;
    assert_eq!(stated.split(' ').count(), profiles.len());
    for (entry, p) in stated.split(' ').zip(profiles) {
        let (version, chips) = entry.split_once(':').unwrap();
        assert_eq!(version, p.version);
        for (name, boot) in [("ad10x", ad102), ("tu10x", TU104), ("gb20x", GB202)] {
            let says = chips.split(',').any(|c| c == name);
            assert_eq!(says, p.boots(&boot), "{version} {name}");
        }
    }
}

/// `modinfo -F nv_rs_profile_gb20x_fw`, by which the desktop scripts look for the GB20x boot files before they stop the
/// desktop, names the files each profile requests.
#[test]
fn the_stated_gb20x_firmware_is_what_each_profile_requests() {
    let header = include_str!("../../../kernel-open/nvidia/nv-rs-profiles.h");
    let (_, line) = header.split_once("NV_RS_PROFILE_GB20X_FW \"").unwrap();
    let stated = line.split('"').next().unwrap();
    let requested: std::vec::Vec<_> = crate::profile::PROFILES
        .iter()
        .map(|p| {
            let path =
                |name: &'static [u8]| core::str::from_utf8(name).unwrap().trim_end_matches('\0');
            let fw = &p.firmware;
            let names = [path(fw.gsp_bootloader_gb20x), path(fw.gsp_fmc_gb20x)];
            use crate::gpu::{gsp_boot::GspFirmwareChipFamily::Gb20x, gsp_ucode};
            let fallback = [
                gsp_ucode::bootloader_firmware_name(Gb20x),
                gsp_ucode::fmc_firmware_name(Gb20x).unwrap(),
            ];
            let requested = core::array::from_fn::<_, 2, _>(|i| {
                if names[i].is_empty() {
                    fallback[i]
                } else {
                    names[i]
                }
            });
            let entry = if names == ["", ""] {
                std::string::String::new()
            } else {
                names.join(",")
            };
            let preflight = if entry.is_empty() {
                "nvidia/gb202/gsp/bootloader-580.bin,nvidia/gb202/gsp/fmc-580.bin"
            } else {
                &entry
            };
            assert_eq!(preflight, requested.join(","));
            std::format!("{}:{}", p.version, entry)
        })
        .collect();
    assert_eq!(stated, requested.join(" "));
}

/// GB20x boots under every profile, with or without GB20x names of its own (the 580 files stand in).
#[test]
fn every_profile_boots_gb20x() {
    use crate::gpu::gsp_boot::GspFirmwareChipFamily as F;
    // GR100 shares the GB20x firmware family but not its heap base: refused
    assert_eq!(F::from_boot_id(&GR100), F::Gb20x);
    for p in PROFILES {
        assert!(p.boots(&GB202), "{}", p.version);
        assert!(p.boots(&BootId::decode(0, 0x192 << 20)), "{}", p.version); // AD102
        assert!(!p.boots(&GR100), "{}", p.version);
    }
}

/// Opt-in check of a real GMCAPI Turing container, e.g.
/// `NV_RS_GMC_TU_CONTAINER=/lib/firmware/nvidia/615.71.09/gsp_tu10x.bin` or
/// `/lib/firmware/nvidia/620.73.04/gsp_tu10x.bin`: its `.fwversion` is a profile's release and it carries the TU104
/// signature. Skipped when unset.
#[test]
fn real_gmc_turing_container_has_profile_version_and_tu104_signature() {
    use crate::gpu::gsp_image::GspFirmware;
    let Ok(path) = std::env::var("NV_RS_GMC_TU_CONTAINER") else {
        return;
    };
    let bytes = std::fs::read(&path).expect("read container");
    let fw = GspFirmware::parse(&bytes).expect("parse container");
    assert!(crate::profile::PROFILES
        .iter()
        .any(|p| fw.validate_version(p.version)));
    let tu104 = crate::gpu::chip_arch::profile_for(0x16, 0x4).unwrap();
    assert!(fw
        .signature_for(&tu104, false)
        .is_some_and(|s| !s.is_empty()));
}
