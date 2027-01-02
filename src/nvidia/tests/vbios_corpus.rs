//! Parser side of `tools/vbios_corpus_check.py`.
//!
//! The two corpus tests are `#[ignore]`d: they need VBIOS images that the repository does not
//! contain. The tool writes a list of image views (one `KEY PATH` pair per line), sets
//! `NV_RS_VBIOS_CORPUS_LIST` and `NV_RS_VBIOS_CORPUS_OUT`, and runs them with `--ignored`.
//! Each view is read at PROM offset 0, as the hardware window shows it. This file prints what
//! the parsers return; the comparison with independent references is in the tool.
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::display_outputs::{read_prom_dcb_board_info_checked_into, BoardDisplayInfo};
use nv_rs_core::gpu::rom_bit::{
    find_bit_token, locate_validated, parse_bit_header, parse_bit_perf_ptrs, read_bit_token,
    BitTokenId,
};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};

fn reader(img: &[u8]) -> impl FnMut(u32) -> Result<u32, ()> + '_ {
    move |off| {
        let o = off as usize;
        img.get(o..o.saturating_add(4))
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or(())
    }
}

fn dcb_pointer(img: &[u8]) -> Option<u32> {
    if img.get(0..2) != Some(&[0x55, 0xaa]) {
        return None;
    }
    img.get(0x36..0x38)
        .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
}

fn dump_dcb(info: &BoardDisplayInfo, s: &mut String) {
    let n = info.outputs.output_count();
    let _ = write!(
        s,
        "\"count\":{},\"conns\":{},\"ccb_present\":{},\"supported_mask\":{},\"ddc_mask\":{},\"boot_mask\":{},\"outputs\":[",
        n,
        info.outputs.connector_count(),
        info.ccb_present,
        info.supported_display_mask(),
        info.ddc_display_mask(),
        info.boot_display_mask()
    );
    for i in 0..n {
        let Some(o) = info.outputs.get(i) else { break };
        let e = o.entry;
        let (ct, cl, hp) = match o.connector {
            Some(c) => (
                i32::from(c.connector_type),
                i32::from(c.location),
                i32::from(c.hotplug_mask),
            ),
            None => (-1, -1, -1),
        };
        let pm = info.pmgr_i2c_port_for_output(i).map_or(-1, i32::from);
        let ax = info.aux_port_for_output(i).map_or(-1, i32::from);
        let _ = write!(
            s,
            "{}{{\"type\":{},\"i2c\":{},\"heads\":{},\"conn\":{},\"bus\":{},\"loc\":{},\"or\":{},\"links\":{},\"ctype\":{},\"cloc\":{},\"chp\":{},\"pmgr\":{},\"aux\":{}}}",
            if i == 0 { "" } else { "," },
            e.dev_type, e.i2c_port, e.head_mask, e.connector_index, e.bus, e.location,
            e.or_mask, e.sor_link_mask, ct, cl, hp, pm, ax
        );
    }
    s.push_str("],\"ccb\":[");
    let mut first = true;
    for (i, p) in info.i2c_ports.iter().enumerate() {
        if let Some(p) = p {
            let _ = write!(
                s,
                "{}{{\"idx\":{},\"raw\":{},\"pmgr\":{},\"aux\":{},\"khz\":{}}}",
                if first { "" } else { "," },
                i,
                p.raw,
                p.pmgr_i2c_port().map_or(-1, i32::from),
                p.aux_port().map_or(-1, i32::from),
                p.speed_khz
            );
            first = false;
        }
    }
    s.push(']');
}

fn dump_bit(img: &[u8], s: &mut String) {
    let Some(off) = locate_validated(img) else {
        s.push_str("\"offset\":null");
        return;
    };
    let _ = write!(s, "\"offset\":{off},\"tokens\":[");
    let off = off as u32;
    if let Ok(hdr) = parse_bit_header(img, off) {
        for i in 0..usize::from(hdr.token_entries) {
            let Ok(t) = read_bit_token(img, off, &hdr, i) else {
                break;
            };
            let _ = write!(
                s,
                "{}[{},{},{},{}]",
                if i == 0 { "" } else { "," },
                t.id,
                t.data_version,
                t.data_size,
                t.data_ptr
            );
        }
    }
    s.push(']');
    if let Ok(Some(tok)) = find_bit_token(img, off, BitTokenId::Perf) {
        match parse_bit_perf_ptrs(img, &tok) {
            Ok(p) => {
                let _ = write!(
                    s,
                    ",\"perf\":{{\"perf\":{},\"memory_clock\":{},\"voltage\":{},\"thermal\":{},\"power_sensors\":{},\"power_capping\":{}}}",
                    p.perf_table_ptr, p.memory_clock_table_ptr, p.voltage_table_ptr,
                    p.thermal_table_ptr, p.power_sensors_ptr, p.power_capping_ptr
                );
            }
            Err(e) => {
                let _ = write!(s, ",\"perf\":{{\"err\":{}}}", e.0);
            }
        }
    }
}

/// One JSON object (without the key) describing what the parsers return for `img`.
fn describe(img: &[u8]) -> String {
    let mut s = String::from("\"dcb\":{");
    let mut info = Box::new(BoardDisplayInfo::empty());
    match catch_unwind(AssertUnwindSafe(|| {
        read_prom_dcb_board_info_checked_into(&mut info, reader(img))
    })) {
        Ok(ok) => {
            let _ = write!(s, "\"ok\":{ok},");
            dump_dcb(&info, &mut s);
        }
        Err(_) => s.push_str("\"ok\":\"PANIC\""),
    }
    s.push_str("},\"bit\":{");
    let mut b = String::new();
    match catch_unwind(AssertUnwindSafe(|| dump_bit(img, &mut b))) {
        Ok(()) => s.push_str(&b),
        Err(_) => s.push_str("\"offset\":\"PANIC\""),
    }
    s.push('}');
    let extended = catch_unwind(AssertUnwindSafe(|| {
        exercise(img);
        exercise_image_chain(img).0
    }));
    let _ = write!(
        s,
        ",\"extended\":\"{}\"",
        if extended.is_ok() { "ok" } else { "PANIC" }
    );
    if let Ok(reach) = extended {
        let _ = write!(
            s,
            ",\"chain\":{{\"valid\":{},\"images\":{},\"pmu_groups\":{}}}",
            reach.valid, reach.images, reach.pmu_groups
        );
    }
    s
}

/// Calls every parser and accessor of the DCB and BIT tables on `img` and discards the results.
fn exercise(img: &[u8]) {
    let mut info = Box::new(BoardDisplayInfo::empty());
    if read_prom_dcb_board_info_checked_into(&mut info, reader(img)) {
        let _ = (
            info.ddc_display_mask(),
            info.supported_display_mask(),
            info.aux_port_mask(),
            info.boot_display_mask(),
        );
        for i in 0..info.outputs.output_count() {
            let _ = (
                info.or_protocol_for_output(i),
                info.pad_link_for_output(i),
                info.hpd_gpio_for_output(i),
                info.pmgr_i2c_port_for_output(i),
                info.aux_port_for_output(i),
                info.dpy_mask_for_aux_port(i as u8),
            );
        }
    }
    let mut sink = String::new();
    dump_bit(img, &mut sink);

    // Exercise image-reachable tables through their BIT pointers on every corpus view.
    let _ = nv_rs_core::gpu::vbios_devinit::parse_devinit_from_rom(img);
    if let Some(bit) = locate_validated(img).and_then(|off| u32::try_from(off).ok()) {
        if let Ok(header) = parse_bit_header(img, bit) {
            for i in 0..usize::from(header.token_entries) {
                let Ok(token) = read_bit_token(img, bit, &header, i) else {
                    break;
                };
                match token.id {
                    id if id == BitTokenId::BiosData as u8 => {
                        let _ = nv_rs_core::gpu::rom_bit::parse_bit_bios_data(img, &token);
                    }
                    id if id == BitTokenId::Clock as u8 => {
                        let _ = nv_rs_core::gpu::rom_bit::parse_bit_clock_ptrs(img, &token);
                    }
                    id if id == BitTokenId::Memory as u8 => {
                        let _ = nv_rs_core::gpu::rom_bit::parse_bit_memory_ptrs(img, &token);
                    }
                    id if id == BitTokenId::Display as u8 => {
                        let _ = nv_rs_core::gpu::rom_bit::parse_bit_display_ptrs(img, &token);
                    }
                    id if id == BitTokenId::Perf as u8 => {
                        if let Ok(ptrs) = parse_bit_perf_ptrs(img, &token) {
                            let mut words = [0;
                                nv_rs_core::gpu::thermal_vbios_table::THERMAL_TABLE_MAX_RECORDS];
                            let _ = nv_rs_core::gpu::thermal_vbios_table::thermal_table_records(
                                img,
                                ptrs.thermal_table_ptr,
                                &mut words,
                            );
                            // The voltage map is BIT 'P' v2 data dword 8, not the voltage
                            // table at dword 3 (`vbios_voltage_map` module docs).
                            let map_ptr = (token.data_version >= 2)
                                .then(|| {
                                    let at = (token.data_ptr as usize).checked_add(32)?;
                                    (token.data_size >= 36)
                                        .then(|| img.get(at..at.checked_add(4)?))
                                        .flatten()
                                })
                                .flatten()
                                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                                .filter(|&ptr| ptr != 0);
                            let byte = |at: u32| img.get(at as usize).copied();
                            if let Some((map_ptr, voltage)) = map_ptr.and_then(|ptr| {
                                nv_rs_core::gpu::vbios_voltage_map::voltage_map20_header(ptr, byte)
                                    .map(|header| (ptr, header))
                            }) {
                                for entry in 0..voltage.entry_count {
                                    let _ = nv_rs_core::gpu::vbios_voltage_map::voltage_map20_entry(
                                        map_ptr, &voltage, entry, byte,
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Ok(fwsec) = nv_rs_core::gpu::ga10x_gsp::find_fwsec(img) {
        let _ = nv_rs_core::gpu::ga10x_gsp::parse_fwsec(img, &fwsec);
        let _ = nv_rs_core::gpu::ga10x_gsp::parse_fwsec_v2(img, &fwsec);
    }
}

/// Pointer remap of the GV100 PMU tables: legacy image length and expansion.
type Remap = (u32, u32);

/// How far the image-chain parsers got: one that refuses its input at once is not exercised.
#[derive(Debug, Default, PartialEq, Eq)]
struct ChainReach {
    valid: bool,
    images: usize,
    pmu_groups: usize,
}

/// The image-chain parsers: the prefix strip and chain validation of a supplied image, and the
/// image list of a PROM capture. Then the GV100 PMU tables with the remap that
/// `pmu_bringup::pmu_vbios_capture` takes from that list.
fn exercise_image_chain(img: &[u8]) -> (ChainReach, Option<Remap>) {
    use nv_rs_core::gpu::{gr_level, rom_descriptors, rom_validate};
    let mut reach = ChainReach::default();
    let mut owned = img.to_vec();
    let Ok(normalized) = rom_descriptors::normalize_prefix(&mut owned) else {
        return (reach, None);
    };
    let rom = &owned[..normalized.bytes];
    // With 0x20 in the source flags `validate` compares this with the PCIR vendor and device words.
    let packed_pci = (|| {
        let at = usize::from(u16::from_le_bytes(rom.get(0x18..0x1a)?.try_into().ok()?)) + 4;
        Some(u32::from_le_bytes(rom.get(at..at + 4)?.try_into().ok()?))
    })()
    .unwrap_or(0);
    // The ACPI reader's flags: 0x4 stops after the first image.
    let _ = rom_validate::validate(rom, packed_pci, 0x27, false, [0; 0x58]);
    // The PROM reader's flags: up to the last image, or to an EFI image, where it stops.
    let accepted = rom_validate::validate(rom, packed_pci, 0x21, false, [0; 0x58])
        .is_ok_and(|v| v.status == NvStatus::OK);
    // Seven images, as the driver's capture.
    let Ok(list) = rom_descriptors::parse_owned_gv100::<7>(rom) else {
        return (reach, None);
    };
    // The list goes past an EFI image, so only both together cover the whole chain.
    reach.valid = accepted;
    let images = list.entries();
    reach.images = images.len();
    let (expansion, base) = gr_level::vbios_expansion(
        images
            .iter()
            .map(|d| (d.relative_offset, d.bytes, d.code_type)),
    );
    reach.pmu_groups = exercise_pmu_tables(rom, (base, expansion));
    (reach, Some((base, expansion)))
}

/// `exercise_pmu_tables` on a file that can have a prefix: the remap is relative to the image.
fn exercise_pmu_tables_of_file(file: &[u8], remap: Remap) -> usize {
    let mut owned = file.to_vec();
    nv_rs_core::gpu::rom_descriptors::normalize_prefix(&mut owned)
        .map_or(0, |n| exercise_pmu_tables(&owned[..n.bytes], remap))
}

/// Builds every GV100 PMU table group and returns how many were accepted. The driver does this on
/// GV100 only; an image of another chip is only untrusted input here.
fn exercise_pmu_tables(rom: &[u8], (base, expansion): Remap) -> usize {
    use nv_rs_core::gpu::{gv100_pmu_tables as pmu, rom_bit};
    // `rom_bit::locate`, as `pmu_vbios_capture` does.
    let Some(vbios) = rom_bit::locate(rom, 0)
        .ok()
        .filter(|found| found.status == NvStatus::OK)
        .and_then(|found| pmu::Vbios::new(rom, found.offset, base, expansion))
    else {
        return 0;
    };
    let _ = pmu::pwr_policy_tgp_limits(&vbios);
    let _ = pmu::extract_vbios_vf_profile(&vbios);
    let _ = pmu::pwr_device_status_shape(&vbios);
    (0..pmu::GROUPS.len())
        .filter(|&index| pmu::emit(&vbios, index, &mut |_, _| {}).is_some())
        .count()
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().map_or(default, |v| {
        let v = v.trim();
        match v.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).expect("hex value"),
            None => v.parse().expect("decimal value"),
        }
    })
}

fn corpus_views() -> Option<Vec<(String, String)>> {
    let list = std::env::var("NV_RS_VBIOS_CORPUS_LIST").ok()?;
    let text = std::fs::read_to_string(list).expect("read NV_RS_VBIOS_CORPUS_LIST");
    Some(
        text.lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(k, p)| (k.to_owned(), p.to_owned()))
            .collect(),
    )
}

#[test]
#[ignore = "needs NV_RS_VBIOS_CORPUS_LIST (run through tools/vbios_corpus_check.py)"]
fn vbios_corpus() {
    let views = corpus_views().expect("NV_RS_VBIOS_CORPUS_LIST not set");
    let out = std::env::var("NV_RS_VBIOS_CORPUS_OUT").expect("NV_RS_VBIOS_CORPUS_OUT not set");
    let mut text = String::new();
    for (key, path) in views {
        let img = std::fs::read(&path).expect("read view");
        let _ = writeln!(text, "{{\"key\":\"{key}\",{}}}", describe(&img));
    }
    std::fs::write(out, text).expect("write NV_RS_VBIOS_CORPUS_OUT");
}

/// xorshift64. State 0 maps to 0 for ever, so a zero seed is refused.
struct Xorshift64(u64);

impl Xorshift64 {
    fn new(seed: u64) -> Self {
        assert_ne!(
            seed, 0,
            "xorshift64 needs a non-zero seed (NV_RS_VBIOS_CORPUS_SEED)"
        );
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Makes the header's bytes sum to zero again, over the size that the header now declares, so that
/// `locate` and `locate_validated` do not reject a changed field for its checksum.
fn fix_bit_checksum(img: &mut [u8], base: usize) {
    let Some(size) = img.get(base + 8).map(|&b| usize::from(b)) else {
        return;
    };
    if let Some(header) = img.get_mut(base..base + size).filter(|h| h.len() >= 12) {
        header[11] = 0;
        header[11] = header.iter().fold(0u8, |a, &b| a.wrapping_sub(b));
    }
}

/// Mutations stay in `base..base + SPAN` (truncations) and `base..base + 0x300` (byte changes).
const SPAN: usize = 0x400;

/// Attempts, distinct mutated inputs and panicking attempts for one image and region.
#[derive(Default)]
struct Tally {
    attempts: u64,
    distinct: u64,
    panics: Vec<u64>,
}

/// `count` mutation attempts after `base` in `img`, each passed to `exercise`: of every ten, one
/// truncation, two boundary values in one structure field, seven changes of 1-4 random bytes. A mutant equals
/// `img` outside `base..base + SPAN`, so its length and the bytes there identify it exactly; an
/// attempt that leaves `img` unchanged or repeats an earlier mutant is not counted as distinct.
fn mutate_region(
    img: &[u8],
    base: usize,
    bit_region: bool,
    count: u64,
    rnd: &mut Xorshift64,
) -> Tally {
    let ident = |m: &[u8]| {
        let (lo, hi) = (base.min(m.len()), (base + SPAN).min(m.len()));
        (m.len(), m[lo..hi].to_vec())
    };
    let unchanged = ident(img);
    let (reach, remap) = exercise_image_chain(img);
    if let Some(remap) = remap {
        // The mutants reach the PMU readers with the same layout as the unchanged image.
        assert_eq!(exercise_pmu_tables_of_file(img, remap), reach.pmu_groups);
    }
    // Structure fields that get boundary values: the BIT version, sizes and count and each token's
    // version, size and pointer; or the first 0x80 bytes of the DCB (header and first entries).
    let mut fields: Vec<usize> = if bit_region {
        (6..11).collect()
    } else {
        (0..0x80).collect()
    };
    if let (true, Ok(hdr)) = (bit_region, parse_bit_header(img, base as u32)) {
        for i in 0..usize::from(hdr.token_entries) {
            let token = usize::from(hdr.header_size) + usize::from(hdr.token_size) * i;
            fields.extend(token + 1..token + 6);
        }
    }
    fields.retain(|&f| f < SPAN && base + f < img.len());
    let mut seen = HashSet::new();
    let mut t = Tally::default();
    for n in 0..count {
        let mut m = img.to_vec();
        if n % 10 == 0 {
            let cut = base + (rnd.next() as usize % SPAN);
            m.truncate(cut.min(m.len()));
        } else if n % 10 <= 2 && !fields.is_empty() {
            let field = fields[rnd.next() as usize % fields.len()];
            m[base + field] = [0, 0xff, 0x7f, 0x80][rnd.next() as usize % 4];
            if bit_region {
                fix_bit_checksum(&mut m, base);
            }
        } else {
            for _ in 0..1 + rnd.next() as usize % 4 {
                let o = base + (rnd.next() as usize % 0x300);
                if o < m.len() {
                    m[o] = rnd.next() as u8;
                }
            }
        }
        t.attempts += 1;
        let id = ident(&m);
        if id != unchanged && seen.insert(id) {
            t.distinct += 1;
        }
        let run = || {
            exercise(&m);
            // The chain is walked again for truncations only. A changed byte breaks the image
            // checksum, so the driver would refuse the image there; the PMU tables are read past
            // that check, with the unchanged image's remap, to give their readers bad values.
            if m.len() != img.len() {
                exercise_image_chain(&m);
            } else if let Some(remap) = remap {
                exercise_pmu_tables_of_file(&m, remap);
            }
        };
        if catch_unwind(AssertUnwindSafe(run)).is_err() {
            t.panics.push(n);
        }
    }
    t
}

/// Byte changes and truncations after the DCB pointer (the scheme of the #1426 corpus check)
/// and in the BIT directory, with `NV_RS_VBIOS_CORPUS_SEED`, so a run repeats. No panic is not
/// semantic correctness: a mutated input has no reference to compare with.
#[test]
#[ignore = "needs NV_RS_VBIOS_CORPUS_LIST (run through tools/vbios_corpus_check.py)"]
fn vbios_corpus_mutations() {
    let views = corpus_views().expect("NV_RS_VBIOS_CORPUS_LIST not set");
    let out =
        std::env::var("NV_RS_VBIOS_CORPUS_FUZZ_OUT").expect("NV_RS_VBIOS_CORPUS_FUZZ_OUT not set");
    let mut rnd = Xorshift64::new(env_u64("NV_RS_VBIOS_CORPUS_SEED", 0x1426));
    let per_image = env_u64("NV_RS_VBIOS_CORPUS_MUTATIONS", 3000);
    let (mut attempts, mut distinct, mut panics) = ([0u64; 2], [0u64; 2], String::new());
    for (key, path) in views {
        let img = std::fs::read(&path).expect("read view");
        let regions = [
            dcb_pointer(&img).map(|d| d as usize),
            locate_validated(&img),
        ];
        for (r, base) in regions.into_iter().enumerate() {
            let Some(base) = base else { continue };
            let t = mutate_region(&img, base, r == 1, per_image, &mut rnd);
            attempts[r] += t.attempts;
            distinct[r] += t.distinct;
            for n in t.panics {
                let _ = write!(
                    panics,
                    "{}\"{key} {} {n}\"",
                    if panics.is_empty() { "" } else { "," },
                    ["dcb", "bit"][r]
                );
            }
        }
    }
    std::fs::write(
        out,
        format!(
            "{{\"attempts\":[{},{}],\"distinct\":[{},{}],\"panics\":[{panics}]}}\n",
            attempts[0], attempts[1], distinct[0], distinct[1]
        ),
    )
    .expect("write NV_RS_VBIOS_CORPUS_FUZZ_OUT");
}

/// An image with a DCB pointer (0x1f0, past the end of the tables) and a BIT with one 'P' token.
fn synthetic_image() -> Vec<u8> {
    let mut img = vec![0u8; 0x200];
    img[0] = 0x55;
    img[1] = 0xaa;
    img[0x36..0x38].copy_from_slice(&0x1f0u16.to_le_bytes());
    let bit = [0xff, 0xb8, b'B', b'I', b'T', 0, 0, 1, 12, 6, 1, 0];
    img[0x100..0x10c].copy_from_slice(&bit);
    let sum = bit.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    img[0x10b] = 0u8.wrapping_sub(sum);
    img[0x10c..0x112].copy_from_slice(&[b'P', 2, 0x68, 0, 0xf0, 0x01]);
    img
}

/// The harness itself on inputs that need no corpus: nothing, a header without tables, and
/// an image whose DCB and BIT pointers lead outside it.
#[test]
fn harness_describes_synthetic_inputs() {
    let empty = describe(&[]);
    assert!(empty.contains("\"dcb\":{\"ok\":false"), "{empty}");
    assert!(empty.contains("},\"bit\":{\"offset\":null"), "{empty}");
    assert_eq!(
        empty.matches('{').count(),
        empty.matches('}').count(),
        "{empty}"
    );
    let mut img = synthetic_image();
    let d = describe(&img);
    assert!(
        d.contains("\"offset\":256,\"tokens\":[[80,2,104,496]]"),
        "{d}"
    );
    assert!(d.contains("\"perf\":{\"err\":55}"), "{d}");
    exercise(&img);
    img.truncate(0x1f4);
    exercise(&img);
}

/// The image-chain parsers get past their first checks on a well-formed one-image ROM,
/// and `describe` reports it; without the PCIR header they stop.
#[test]
fn harness_reaches_the_image_chain_parsers() {
    let mut img = synthetic_image();
    img.resize(0x400, 0);
    img[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes());
    img[0x40..0x44].copy_from_slice(b"PCIR");
    img[0x44..0x48].copy_from_slice(&[0xde, 0x10, 0x81, 0x1d]);
    img[0x4a] = 0x18;
    img[0x4f] = 3; // display controller
    img[0x50] = 2; // 0x400 bytes
    img[0x55] = 0x80; // last image
    img[0x3ff] = img.iter().fold(0u8, |a, &b| a.wrapping_sub(b));
    let (reach, _) = exercise_image_chain(&img);
    assert_eq!((reach.valid, reach.images), (true, 1));
    let d = describe(&img);
    assert!(d.contains("\"chain\":{\"valid\":true,\"images\":1,"), "{d}");
    // A good first image does not make the chain valid when the second one has no PCIR header.
    let mut chain = img.clone();
    chain[0x55] = 0; // not the last image
    chain[0x3ff] = chain[0x3ff].wrapping_add(0x80); // keep the image checksum
    chain.extend_from_slice(&img);
    assert!(exercise_image_chain(&chain).0.valid);
    chain[0x440] = 0;
    assert_eq!(exercise_image_chain(&chain).0, ChainReach::default());
    // The same with an EFI image between them, where `validate` stops and accepts.
    chain[0x440] = b'P';
    chain[0x454] = 3;
    chain[0x455] = 0;
    chain.extend_from_slice(&img);
    let (reach, _) = exercise_image_chain(&chain);
    assert_eq!((reach.valid, reach.images), (true, 3));
    chain[0x840] = 0;
    assert_eq!(exercise_image_chain(&chain).0, ChainReach::default());
    img[0x3ff] = img[0x3ff].wrapping_add(img[0x40]); // keep the image checksum
    img[0x40] = 0;
    assert_eq!(exercise_image_chain(&img).0, ChainReach::default());
}

/// A changed BIT header field survives `locate_validated` only when the checksum follows it.
#[test]
fn fixed_checksum_keeps_a_changed_bit_header() {
    let mut img = synthetic_image();
    img[0x109] = 0x7f; // token size
    assert_eq!(locate_validated(&img), None);
    fix_bit_checksum(&mut img, 0x100);
    assert_eq!(locate_validated(&img), Some(0x100));
    img[0x108] = 0xff; // token directory past the end of the image
    fix_bit_checksum(&mut img, 0x100);
    assert_eq!(locate_validated(&img), None);
}

/// The mutation engine on the synthetic image (zero-padded so both regions have room): every
/// attempt is counted, most give a distinct input, none panics, and the same seed repeats the run.
#[test]
fn harness_mutates_synthetic_input() {
    let mut img = synthetic_image();
    img.resize(0x600, 0);
    for base in [0x1f0, 0x100] {
        let t = mutate_region(&img, base, base == 0x100, 500, &mut Xorshift64::new(0x1426));
        assert_eq!(t.attempts, 500);
        assert!(t.distinct > 300 && t.distinct <= 500, "{}", t.distinct);
        assert!(t.panics.is_empty(), "{:?}", t.panics);
        let again = mutate_region(&img, base, base == 0x100, 500, &mut Xorshift64::new(0x1426));
        assert_eq!(again.distinct, t.distinct);
    }
}

#[test]
#[should_panic(expected = "non-zero seed")]
fn harness_refuses_zero_seed() {
    let _ = Xorshift64::new(0);
}
