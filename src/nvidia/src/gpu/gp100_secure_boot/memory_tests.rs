// SPDX-License-Identifier: LicenseRef-MITNC-1.1
extern crate std;
use super::{
    super::card::{with_images, Card, PMU, VRAM},
    *,
};
use crate::gpu::stage::GPU_IS_LOST;
use std::{vec, vec::Vec};

/// The parts of a layout in their order, with their sizes.
fn parts(layout: Layout) -> [(u64, u64); 7] {
    [
        (layout.shadow(), REGION_BYTES.into()),
        (layout.wpr(), REGION_BYTES.into()),
        (layout.code(), CODE_BYTES as u64),
        (layout.instance(), TABLE_BYTES as u64),
        (layout.mmu_write(), MMU_BUFFER_BYTES),
        (layout.mmu_read(), MMU_BUFFER_BYTES),
        (layout.surface(), SURFACE_BYTES),
    ]
}

#[test]
fn the_layout_stays_in_the_guard_above_the_allocator() {
    // The smallest size, both boards without and with ECC, and one that is no multiple of 256 KiB.
    let sizes = [640 << 20, 12 << 30, 45 << 28, 15 << 30, VRAM - 0x1_1000];
    for vram in sizes.into_iter().chain([VRAM]) {
        let layout = Layout::new(vram, &[]).unwrap();
        let (allocator_end, ..) = legacy_vram_window(ChipId::Gp100, vram);
        assert!(layout.shadow() >= allocator_end, "{vram:#x}");
        assert_eq!(layout.shadow() % 0x4_0000, 0);
        assert_eq!(layout.wpr() - layout.shadow(), 0x10_0000);
        assert_eq!(layout.surface() % 0x1000, 0);
        let mut free = 0;
        for (start, bytes) in parts(layout) {
            assert!(free <= start, "{start:#x}");
            free = start + bytes;
        }
        assert!(free <= vram);
    }
    let addresses = parts(Layout::new(VRAM, &[]).unwrap()).map(|part| part.0);
    let expected = [
        0x3_fe00_0000,
        0x3_fe10_0000,
        0x3_fe20_0000,
        0x3_fe21_0000,
        0x3_fe22_0000,
        0x3_fe24_0000,
        0x3_fe26_0000,
    ];
    assert_eq!(addresses, expected);
    // The allocator comes closer to the end of video memory than the region does.
    for vram in [0, 16 << 20, 512 << 20, (640 << 20) - 0x1000, 6 << 30] {
        assert_eq!(Layout::new(vram, &[]), None, "{vram:#x}");
    }
}

#[test]
fn a_retired_page_in_the_layout_is_refused() {
    let layout = Layout::new(VRAM, &[]).unwrap();
    let (first, end) = (layout.shadow(), layout.surface() + SURFACE_BYTES);
    // The first page, one in the middle, the last, and addresses that are not the page's first.
    let middle = layout.code() + 0x3000;
    for page in [first, first + 0xfff, middle, end - 0x1000, end - 1] {
        assert_eq!(Layout::new(VRAM, &[0, page]), None, "{page:#x}");
    }
    let outside = [0, first - 0x1000, first - 1, end, VRAM, u64::MAX];
    assert_eq!(Layout::new(VRAM, &outside), Some(layout));
}

#[test]
fn the_page_tables_map_the_code_and_the_surface_and_nothing_else() {
    let layout = Layout::new(VRAM, &[]).unwrap();
    let mut tables = vec![0xee; TABLE_BYTES];
    layout.page_tables(&mut tables).unwrap();
    let mut card = Card::new();
    card.put(layout.instance(), &tables);
    card.set(PMU + 0x480, 1 << 30 | (layout.instance() >> 12) as u32);
    for offset in [0, 0x1000, 0xfffc] {
        assert_eq!(card.translate(CODE_VA + offset), layout.code() + offset);
    }
    // The first page, both sides of the border between its two tables, the last page.
    for offset in [0, 0x1f_f000, 0x20_0000, 0x20_7000] {
        let at = card.translate(SURFACE_VA + offset);
        assert_eq!(at, layout.surface() + offset);
    }
    let entries = tables.as_chunks::<8>().0.iter();
    let used = entries.filter(|entry| **entry != [0; 8]).count();
    // The instance block, four directories, the surface's two tables, 16 and 0x208 pages.
    assert_eq!(used, 2 + 4 + 2 + 16 + 0x208);
    let short = &mut tables[..0x7000];
    assert_eq!(layout.page_tables(short), Err(Error::Firmware));
}

#[test]
fn everything_a_start_needs_is_written_in_its_order() {
    let mut card = Card::new();
    let layout = with_images(|layout, images| {
        assert_eq!(write(&mut card, layout, images), Ok(()));
        for (at, bytes) in [
            (layout.shadow(), images.region),
            (layout.wpr(), images.region),
            (layout.code(), images.load.bytes),
            (layout.instance(), images.tables),
        ] {
            assert!(card.holds(at, bytes), "{at:#x}");
        }
        layout
    });
    for buffer in [layout.mmu_write(), layout.mmu_read()] {
        for at in (buffer..buffer + MMU_BUFFER_BYTES).step_by(4) {
            assert_eq!(card.word(at), 0);
        }
    }
    let surface = layout.surface();
    for at in (surface..surface + SURFACE_BYTES).step_by(4) {
        let expected = match at - surface {
            0x1_0600 => surface as u32,
            0x1_0604 => (surface >> 32) as u32,
            _ => 0,
        };
        assert_eq!(card.word(at), expected, "{at:#x}");
    }
    // The copy comes before the region, and the window is back.
    let mut starts: Vec<u64> = card.stores.clone();
    starts.retain(|at| parts(layout).iter().any(|part| part.0 == *at));
    let order = [
        layout.shadow(),
        surface,
        layout.wpr(),
        layout.code(),
        layout.instance(),
        layout.mmu_write(),
        layout.mmu_read(),
    ];
    assert_eq!(starts, order);
    card.assert_registers_restored();
}

#[test]
fn memory_is_read_across_a_border_of_the_window() {
    let mut card = Card::new();
    let address = Layout::new(VRAM, &[]).unwrap().surface() + 0xfffc;
    card.put(address, &[1, 2, 3, 4, 5, 6, 7, 8]);
    let mut bytes = [0; 8];
    assert_eq!(fetch(&mut card, address, &mut bytes), Ok(()));
    assert_eq!(bytes, [1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(card.stores.is_empty());
    card.assert_registers_restored();
}

#[test]
fn a_word_that_is_not_kept_is_an_error() {
    let layout = Layout::new(VRAM, &[]).unwrap();
    // Next to a border of the 64 KiB window, and the surface's own address.
    let words = [layout.wpr() + 0xfffc, layout.surface() + 0x1_0600];
    for at in words {
        let mut card = Card::new();
        card.stuck = Some(at);
        let written = with_images(|layout, images| write(&mut card, layout, images));
        assert_eq!(written, Err(Error::Memory), "{at:#x}");
        card.assert_registers_restored();
    }
}

#[test]
fn the_window_is_put_back_also_after_a_failed_write_of_it() {
    let written = |card: &mut Card| with_images(|layout, images| write(card, layout, images));
    let window = 0x1700;
    let mut card = Card::new();
    let before = card.get(window);
    card.refused = Some((window, 0));
    assert_eq!(written(&mut card), Err(Error::Register(GPU_IS_LOST)));
    assert_eq!(card.writes, [(window, before)]);
    // The error of the write that failed first counts.
    let mut card = Card::new();
    card.refused = Some((window, before));
    card.stuck = with_images(|layout, _| Some(layout.shadow()));
    assert_eq!(written(&mut card), Err(Error::Memory));
    // A fault word is no window to go back to.
    let mut card = Card::new();
    card.set(window, 0xbadf_1100);
    assert_eq!(written(&mut card), Err(Error::Fault));
    assert!(card.writes.is_empty() && card.stores.is_empty());
}

#[test]
fn images_of_a_wrong_size_are_refused_before_the_first_write() {
    let refused = |change: fn(&mut Images<'_>)| {
        let mut card = Card::new();
        with_images(|layout, images| {
            let mut images = Images { ..*images };
            change(&mut images);
            assert_eq!(write(&mut card, layout, &images), Err(Error::Firmware));
        });
        assert!(card.stores.is_empty() && card.writes.is_empty());
    };
    refused(|images| images.region = &images.region[4..]);
    refused(|images| images.region = &[]);
    refused(|images| images.tables = &images.tables[4..]);
    refused(|images| images.load.bytes = &images.load.bytes[4..]);
    refused(|images| images.unload.bytes = &[]);
    // An image and its firmware belong together.
    refused(|images| images.unload.firmware = images.load.firmware);
}
