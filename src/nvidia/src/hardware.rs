//! Recovered static admission and firmware-selection gates. No GPU initialization.
//! Provenance: abi/hardware; original580.178.04 ELF and packaged product matrix.
#[rustfmt::skip]
mod generated;
#[rustfmt::skip]
mod device_names;
#[cfg(test)]
#[rustfmt::skip]
mod device_name_vectors;
#[cfg(test)]
mod device_name_tests;
pub use generated::{CHIPS, LEGACY, PRODUCTS};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Proprietary,
    BothGsp,
    OpenOnly,
}
#[derive(Debug, Clone, Copy)]
pub struct Product {
    pub device: u16,
    pub subvendor: Option<u16>,
    pub subdevice: Option<u16>,
    pub name: &'static str,
    pub route: Route,
}
#[derive(Debug, Clone, Copy)]
pub struct Legacy {
    pub device: u16,
    pub subvendor: u16,
    pub subdevice: u16,
    pub branch: u8,
}
#[derive(Debug, Clone, Copy)]
pub struct ChipTuple {
    pub architecture: u32,
    pub implementation: u32,
    pub soc: u32,
}
/// Ex-mining CMP cards unlocked for full CUDA compute, P2P, and (on CMP 100-210 GV100)
/// 1107 MHz HBM2 overclocking without mining-only driver locks.
pub const CMP_UNLOCK_PRODUCTS: &[Product] = &[
    Product {
        device: 0x15c2,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 100-100 (GP100 Unlocked)",
        route: Route::Proprietary,
    },
    Product {
        device: 0x1db8,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 100-210 (GV100 Unlocked)",
        route: Route::Proprietary,
    },
    Product {
        device: 0x1d84,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 100-210 (GV100 Unlocked)",
        route: Route::Proprietary,
    },
    // CMP 100-200 (pci.ids `1d83  GV100 [CMP 100-200]`): 6 GB HBM2.
    // It has no row in the 580.178.04 product matrix, so it is admitted here.
    Product {
        device: 0x1d83,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 100-200 (GV100 Unlocked)",
        route: Route::Proprietary,
    },
    // Tesla T10 16GB (pci.ids `1e37  TU102GL [Tesla T10 16GB / GRID RTX T10-2/T10-4/T10-8]`,
    // subsystems 10de:1304/1370). Headless datacenter TU102GL, same silicon and GSP route as the
    // Quadro RTX 6000 (0x1e30); it has no row in the 580.178.04 product matrix, so without this
    // entry KernelGpu::prepare ends the probe in -ENODEV after BAR setup.
    Product {
        device: 0x1e37,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA Tesla T10 16GB",
        route: Route::BothGsp,
    },
    // Second CMP 100-210 PCI ID (pci.ids `1df4  GV100 [CMP 100-210]`, #399). Like 0x1d84 it
    // has no row in the 580.178.04 product matrix, so it is admitted from this list only.
    Product {
        device: 0x1df4,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 100-210 (GV100 Unlocked)",
        route: Route::Proprietary,
    },
    Product {
        device: 0x20b9,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 170HX (GA100 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x20c2,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 170HX 8GB (GA100 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x2082,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 170HX 10GB (GA100 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x1e09,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 50HX (TU102 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x220d,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 90HX (GA102 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x220a,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 70HX (GA104 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x220c,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 70HX (GA104 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x1f0b,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 40HX (TU106 Unlocked)",
        route: Route::BothGsp,
    },
    Product {
        device: 0x1f0c,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA CMP 30HX (TU116 Unlocked)",
        route: Route::BothGsp,
    },
    // GP102 mining SKU (arch 0x13/impl 0x02), same silicon as GTX 1080 Ti. Headless: no
    // display features are attached here.
    Product {
        device: 0x1b07,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA P102-100 (GP102 Unlocked)",
        route: Route::Proprietary,
    },
    // NVIDIA GB10 / GB20B (shipping DGX Spark P4242 reports subsystem 10de:0000, whereas
    // the pinned 580.178.04 product matrix only lists 10de:21ec; without this fallback
    // KernelGpu::prepare rejects shipping DGX Spark silicon with -ENODEV).
    Product {
        device: 0x2e12,
        subvendor: None,
        subdevice: None,
        name: "NVIDIA GB10",
        route: Route::OpenOnly,
    },
];

/// Post-580.178.04 products that do not exist in the hash-pinned fixtures.
///
/// `abi/hardware/{provenance,product-matrix,chip-tuples,pci-blacklist}.json`
/// remain the untouched 580.178.04 `nv-kernel.o_binary` baseline. Entries here
/// are consulted only after the pinned tables, so existing IDs keep precedence.
///
/// NVIDIA 620.85.02 userspace / R620 driver release:
/// - `10de:2f06` = GB205 GeForce RTX 5060 (live silicon: GALAX `1b4c:2294`,
///   VBIOS `98.05.5F.00.C7`, 8 GiB; GSP-RM boot verified with R620).
pub const POST_580_PRODUCTS: &[Product] = &[Product {
    device: 0x2f06,
    subvendor: None,
    subdevice: None,
    name: "NVIDIA GeForce RTX 5060",
    route: Route::OpenOnly,
}];

/// Post-580.178.04 chip tuples kept outside the pinned 113-entry `CHIPS`
/// factory gate. `CHIPS` and `chip_dispatch` stay byte-for-byte the original
/// 580.178.04 dispatch table; runtime admission consults this overlay too.
///
/// R620 620.85.02: `(arch 0x1b, impl 0x0a)` = GB205 (RTX 5060 `10de:2f06`).
pub const POST_580_CHIPS: &[ChipTuple] = &[ChipTuple {
    architecture: 0x1b,
    implementation: 0x0a,
    soc: 0,
}];

/// Kepler GK10x (`GK104`/`GK106`/`GK107`) products and chip tuples sourced from the
/// NVIDIA 470.256.02 oracle rather than the pinned 580.178.04 fixtures.
///
/// The 580 product matrix starts at Maxwell, and its legacy blacklist marks the
/// 470-era Kepler branch unsupported (`branch: 8`), so these entries are admitted
/// explicitly as an overlay. Chip tuples (`arch 0x0e`, impls 4/6/7) match the
/// 470 82-row chip table in `analysis/closed-driver-470/chip-tuples.json`
/// (indices 17..19). PCI IDs and names are from the host `pci.ids`
/// (sha256 6537dd81c73e63a39897a50be13ba2b177ba25b3e49c71ac92e667bbda179f39).
/// The pinned tables in `abi/hardware/` remain byte-identical.
#[rustfmt::skip]
pub const KEPLER_PRODUCTS: &[Product] = &[
    Product { device: 0x0fc0, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640 OEM", route: Route::Proprietary }, // GK107 [GeForce GT 640 OEM]
    Product { device: 0x0fc1, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640", route: Route::Proprietary }, // GK107 [GeForce GT 640]
    Product { device: 0x0fc2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 630 OEM", route: Route::Proprietary }, // GK107 [GeForce GT 630 OEM]
    Product { device: 0x0fc4, subvendor: None, subdevice: None, name: "NVIDIA D14P1-15", route: Route::Proprietary }, // GK107 [D14P1-15]
    Product { device: 0x0fc5, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 1030", route: Route::Proprietary }, // GK107 [GeForce GT 1030]
    Product { device: 0x0fc6, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 650", route: Route::Proprietary }, // GK107 [GeForce GTX 650]
    Product { device: 0x0fc8, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 740", route: Route::Proprietary }, // GK107 [GeForce GT 740]
    Product { device: 0x0fc9, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 730", route: Route::Proprietary }, // GK107 [GeForce GT 730]
    Product { device: 0x0fcb, subvendor: None, subdevice: None, name: "NVIDIA EXK107", route: Route::Proprietary }, // GK107 [EXK107]
    Product { device: 0x0fcc, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 720", route: Route::Proprietary }, // GK107 [GeForce GT 720]
    Product { device: 0x0fcd, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 755M", route: Route::Proprietary }, // GK107M [GeForce GT 755M]
    Product { device: 0x0fce, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640M LE", route: Route::Proprietary }, // GK107M [GeForce GT 640M LE]
    Product { device: 0x0fcf, subvendor: None, subdevice: None, name: "NVIDIA GEN3 ESI", route: Route::Proprietary }, // GK107 [GEN3 ESI]
    Product { device: 0x0fd0, subvendor: None, subdevice: None, name: "NVIDIA NB1G", route: Route::Proprietary }, // GK107 [NB1G]
    Product { device: 0x0fd1, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 650M", route: Route::Proprietary }, // GK107M [GeForce GT 650M]
    Product { device: 0x0fd2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640M", route: Route::Proprietary }, // GK107M [GeForce GT 640M]
    Product { device: 0x0fd3, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640M LE", route: Route::Proprietary }, // GK107M [GeForce GT 640M LE]
    Product { device: 0x0fd4, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660M", route: Route::Proprietary }, // GK107M [GeForce GTX 660M]
    Product { device: 0x0fd5, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 650M Mac Edition", route: Route::Proprietary }, // GK107M [GeForce GT 650M Mac Edition]
    Product { device: 0x0fd6, subvendor: None, subdevice: None, name: "NVIDIA N13P-GS-W", route: Route::Proprietary }, // GK107M [N13P-GS-W]
    Product { device: 0x0fd7, subvendor: None, subdevice: None, name: "NVIDIA GK107-GTX", route: Route::Proprietary }, // GK107 [GK107-GTX]
    Product { device: 0x0fd8, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 640M Mac Edition", route: Route::Proprietary }, // GK107M [GeForce GT 640M Mac Edition]
    Product { device: 0x0fd9, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 645M", route: Route::Proprietary }, // GK107M [GeForce GT 645M]
    Product { device: 0x0fda, subvendor: None, subdevice: None, name: "NVIDIA GK107-ES-A1", route: Route::Proprietary }, // GK107 [GK107-ES-A1]
    Product { device: 0x0fdb, subvendor: None, subdevice: None, name: "NVIDIA GK107-ESP-A1", route: Route::Proprietary }, // GK107 [GK107-ESP-A1]
    Product { device: 0x0fdc, subvendor: None, subdevice: None, name: "NVIDIA GK107-INT22-A1", route: Route::Proprietary }, // GK107 [GK107-INT22-A1]
    Product { device: 0x0fdd, subvendor: None, subdevice: None, name: "NVIDIA GK107-INT11-A1", route: Route::Proprietary }, // GK107 [GK107-INT11-A1]
    Product { device: 0x0fde, subvendor: None, subdevice: None, name: "NVIDIA GK107-ES-KA-E1", route: Route::Proprietary }, // GK107 [GK107-ES-KA-E1]
    Product { device: 0x0fdf, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 740M", route: Route::Proprietary }, // GK107M [GeForce GT 740M]
    Product { device: 0x0fe0, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660M Mac Edition", route: Route::Proprietary }, // GK107M [GeForce GTX 660M Mac Edition]
    Product { device: 0x0fe1, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 730M", route: Route::Proprietary }, // GK107M [GeForce GT 730M]
    Product { device: 0x0fe2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 745M", route: Route::Proprietary }, // GK107M [GeForce GT 745M]
    Product { device: 0x0fe3, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 745M", route: Route::Proprietary }, // GK107M [GeForce GT 745M]
    Product { device: 0x0fe4, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 750M", route: Route::Proprietary }, // GK107M [GeForce GT 750M]
    Product { device: 0x0fe5, subvendor: None, subdevice: None, name: "NVIDIA GeForce K340 USM", route: Route::Proprietary }, // GK107 [GeForce K340 USM]
    Product { device: 0x0fe6, subvendor: None, subdevice: None, name: "NVIDIA GRID K1 NVS USM", route: Route::Proprietary }, // GK107 [GRID K1 NVS USM]
    Product { device: 0x0fe7, subvendor: None, subdevice: None, name: "NVIDIA GRID K100 vGPU", route: Route::Proprietary }, // GK107GL [GRID K100 vGPU]
    Product { device: 0x0fe8, subvendor: None, subdevice: None, name: "NVIDIA N14P-GS", route: Route::Proprietary }, // GK107M [N14P-GS]
    Product { device: 0x0fe9, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 750M Mac Edition", route: Route::Proprietary }, // GK107M [GeForce GT 750M Mac Edition]
    Product { device: 0x0fea, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 755M Mac Edition", route: Route::Proprietary }, // GK107M [GeForce GT 755M Mac Edition]
    Product { device: 0x0fec, subvendor: None, subdevice: None, name: "NVIDIA GeForce 710A", route: Route::Proprietary }, // GK107M [GeForce 710A]
    Product { device: 0x0fed, subvendor: None, subdevice: None, name: "NVIDIA GeForce 820M", route: Route::Proprietary }, // GK107M [GeForce 820M]
    Product { device: 0x0fee, subvendor: None, subdevice: None, name: "NVIDIA GeForce 810M", route: Route::Proprietary }, // GK107M [GeForce 810M]
    Product { device: 0x0fef, subvendor: None, subdevice: None, name: "NVIDIA GRID K340", route: Route::Proprietary }, // GK107GL [GRID K340]
    Product { device: 0x0ff0, subvendor: None, subdevice: None, name: "NVIDIA NB1Q", route: Route::Proprietary }, // GK107 [NB1Q]
    Product { device: 0x0ff1, subvendor: None, subdevice: None, name: "NVIDIA NVS 1000", route: Route::Proprietary }, // GK107 [NVS 1000]
    Product { device: 0x0ff2, subvendor: None, subdevice: None, name: "NVIDIA GRID K1", route: Route::Proprietary }, // GK107GL [GRID K1]
    Product { device: 0x0ff3, subvendor: None, subdevice: None, name: "NVIDIA Quadro K420", route: Route::Proprietary }, // GK107GL [Quadro K420]
    Product { device: 0x0ff5, subvendor: None, subdevice: None, name: "NVIDIA GRID K1 Tesla USM", route: Route::Proprietary }, // GK107GL [GRID K1 Tesla USM]
    Product { device: 0x0ff6, subvendor: None, subdevice: None, name: "NVIDIA Quadro K1100M", route: Route::Proprietary }, // GK107GLM [Quadro K1100M]
    Product { device: 0x0ff7, subvendor: None, subdevice: None, name: "NVIDIA GRID K140Q vGPU", route: Route::Proprietary }, // GK107GL [GRID K140Q vGPU]
    Product { device: 0x0ff8, subvendor: None, subdevice: None, name: "NVIDIA Quadro K500M", route: Route::Proprietary }, // GK107GLM [Quadro K500M]
    Product { device: 0x0ff9, subvendor: None, subdevice: None, name: "NVIDIA Quadro K2000D", route: Route::Proprietary }, // GK107GL [Quadro K2000D]
    Product { device: 0x0ffa, subvendor: None, subdevice: None, name: "NVIDIA Quadro K600", route: Route::Proprietary }, // GK107GL [Quadro K600]
    Product { device: 0x0ffb, subvendor: None, subdevice: None, name: "NVIDIA Quadro K2000M", route: Route::Proprietary }, // GK107GLM [Quadro K2000M]
    Product { device: 0x0ffc, subvendor: None, subdevice: None, name: "NVIDIA Quadro K1000M", route: Route::Proprietary }, // GK107GLM [Quadro K1000M]
    Product { device: 0x0ffd, subvendor: None, subdevice: None, name: "NVIDIA NVS 510", route: Route::Proprietary }, // GK107 [NVS 510]
    Product { device: 0x0ffe, subvendor: None, subdevice: None, name: "NVIDIA Quadro K2000", route: Route::Proprietary }, // GK107GL [Quadro K2000]
    Product { device: 0x0fff, subvendor: None, subdevice: None, name: "NVIDIA Quadro 410", route: Route::Proprietary }, // GK107GL [Quadro 410]
    Product { device: 0x1180, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 680", route: Route::Proprietary }, // GK104 [GeForce GTX 680]
    Product { device: 0x1182, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760 Ti", route: Route::Proprietary }, // GK104 [GeForce GTX 760 Ti]
    Product { device: 0x1183, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660 Ti", route: Route::Proprietary }, // GK104 [GeForce GTX 660 Ti]
    Product { device: 0x1184, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 770", route: Route::Proprietary }, // GK104 [GeForce GTX 770]
    Product { device: 0x1185, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660 OEM", route: Route::Proprietary }, // GK104 [GeForce GTX 660 OEM]
    Product { device: 0x1186, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660 Ti", route: Route::Proprietary }, // GK104 [GeForce GTX 660 Ti]
    Product { device: 0x1187, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760", route: Route::Proprietary }, // GK104 [GeForce GTX 760]
    Product { device: 0x1188, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 690", route: Route::Proprietary }, // GK104 [GeForce GTX 690]
    Product { device: 0x1189, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 670", route: Route::Proprietary }, // GK104 [GeForce GTX 670]
    Product { device: 0x118a, subvendor: None, subdevice: None, name: "NVIDIA GRID K520", route: Route::Proprietary }, // GK104GL [GRID K520]
    Product { device: 0x118b, subvendor: None, subdevice: None, name: "NVIDIA GRID K2 GeForce USM", route: Route::Proprietary }, // GK104GL [GRID K2 GeForce USM]
    Product { device: 0x118c, subvendor: None, subdevice: None, name: "NVIDIA GRID K2 NVS USM", route: Route::Proprietary }, // GK104 [GRID K2 NVS USM]
    Product { device: 0x118d, subvendor: None, subdevice: None, name: "NVIDIA GRID K200 vGPU", route: Route::Proprietary }, // GK104GL [GRID K200 vGPU]
    Product { device: 0x118e, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760 OEM", route: Route::Proprietary }, // GK104 [GeForce GTX 760 OEM]
    Product { device: 0x118f, subvendor: None, subdevice: None, name: "NVIDIA Tesla K10", route: Route::Proprietary }, // GK104GL [Tesla K10]
    Product { device: 0x1191, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760 Rev. 2", route: Route::Proprietary }, // GK104 [GeForce GTX 760 Rev. 2]
    Product { device: 0x1193, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760 Ti OEM", route: Route::Proprietary }, // GK104 [GeForce GTX 760 Ti OEM]
    Product { device: 0x1194, subvendor: None, subdevice: None, name: "NVIDIA Tesla K8", route: Route::Proprietary }, // GK104GL [Tesla K8]
    Product { device: 0x1195, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660 Rev. 2", route: Route::Proprietary }, // GK104 [GeForce GTX 660 Rev. 2]
    Product { device: 0x1198, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 880M", route: Route::Proprietary }, // GK104M [GeForce GTX 880M]
    Product { device: 0x1199, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 870M", route: Route::Proprietary }, // GK104M [GeForce GTX 870M]
    Product { device: 0x119a, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 860M", route: Route::Proprietary }, // GK104M [GeForce GTX 860M]
    Product { device: 0x119d, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 775M Mac Edition", route: Route::Proprietary }, // GK104M [GeForce GTX 775M Mac Edition]
    Product { device: 0x119e, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 780M Mac Edition", route: Route::Proprietary }, // GK104M [GeForce GTX 780M Mac Edition]
    Product { device: 0x119f, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 780M", route: Route::Proprietary }, // GK104M [GeForce GTX 780M]
    Product { device: 0x11a0, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 680M", route: Route::Proprietary }, // GK104M [GeForce GTX 680M]
    Product { device: 0x11a1, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 670MX", route: Route::Proprietary }, // GK104M [GeForce GTX 670MX]
    Product { device: 0x11a2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 675MX Mac Edition", route: Route::Proprietary }, // GK104M [GeForce GTX 675MX Mac Edition]
    Product { device: 0x11a3, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 680MX", route: Route::Proprietary }, // GK104M [GeForce GTX 680MX]
    Product { device: 0x11a4, subvendor: None, subdevice: None, name: "NVIDIA GK104-ESA", route: Route::Proprietary }, // GK104 [GK104-ESA]
    Product { device: 0x11a5, subvendor: None, subdevice: None, name: "NVIDIA GK104-ESA", route: Route::Proprietary }, // GK104 [GK104-ESA]
    Product { device: 0x11a7, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 675MX", route: Route::Proprietary }, // GK104M [GeForce GTX 675MX]
    Product { device: 0x11a8, subvendor: None, subdevice: None, name: "NVIDIA Quadro K5100M", route: Route::Proprietary }, // GK104GLM [Quadro K5100M]
    Product { device: 0x11a9, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 870M", route: Route::Proprietary }, // GK104M [GeForce GTX 870M]
    Product { device: 0x11aa, subvendor: None, subdevice: None, name: "NVIDIA GK104-INT", route: Route::Proprietary }, // GK104 [GK104-INT]
    Product { device: 0x11ac, subvendor: None, subdevice: None, name: "NVIDIA GK104-CS", route: Route::Proprietary }, // GK104 [GK104-CS]
    Product { device: 0x11af, subvendor: None, subdevice: None, name: "NVIDIA GRID IceCube", route: Route::Proprietary }, // GK104GLM [GRID IceCube]
    Product { device: 0x11b0, subvendor: None, subdevice: None, name: "NVIDIA GRID K240Q / K260Q vGPU", route: Route::Proprietary }, // GK104GL [GRID K240Q / K260Q vGPU]
    Product { device: 0x11b1, subvendor: None, subdevice: None, name: "NVIDIA GRID K2 Tesla USM", route: Route::Proprietary }, // GK104GL [GRID K2 Tesla USM]
    Product { device: 0x11b4, subvendor: None, subdevice: None, name: "NVIDIA Quadro K4200", route: Route::Proprietary }, // GK104GL [Quadro K4200]
    Product { device: 0x11b6, subvendor: None, subdevice: None, name: "NVIDIA Quadro K3100M", route: Route::Proprietary }, // GK104GLM [Quadro K3100M]
    Product { device: 0x11b7, subvendor: None, subdevice: None, name: "NVIDIA Quadro K4100M", route: Route::Proprietary }, // GK104GLM [Quadro K4100M]
    Product { device: 0x11b8, subvendor: None, subdevice: None, name: "NVIDIA Quadro K5100M", route: Route::Proprietary }, // GK104GLM [Quadro K5100M]
    Product { device: 0x11b9, subvendor: None, subdevice: None, name: "NVIDIA GK104GLM", route: Route::Proprietary }, // GK104GLM
    Product { device: 0x11ba, subvendor: None, subdevice: None, name: "NVIDIA Quadro K5000", route: Route::Proprietary }, // GK104GL [Quadro K5000]
    Product { device: 0x11bb, subvendor: None, subdevice: None, name: "NVIDIA Quadro 4100", route: Route::Proprietary }, // GK104GL [Quadro 4100]
    Product { device: 0x11bc, subvendor: None, subdevice: None, name: "NVIDIA Quadro K5000M", route: Route::Proprietary }, // GK104GLM [Quadro K5000M]
    Product { device: 0x11bd, subvendor: None, subdevice: None, name: "NVIDIA Quadro K4000M", route: Route::Proprietary }, // GK104GLM [Quadro K4000M]
    Product { device: 0x11be, subvendor: None, subdevice: None, name: "NVIDIA Quadro K3000M", route: Route::Proprietary }, // GK104GLM [Quadro K3000M]
    Product { device: 0x11bf, subvendor: None, subdevice: None, name: "NVIDIA GRID K2", route: Route::Proprietary }, // GK104GL [GRID K2]
    Product { device: 0x11c0, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 660", route: Route::Proprietary }, // GK106 [GeForce GTX 660]
    Product { device: 0x11c1, subvendor: None, subdevice: None, name: "NVIDIA D14P2-30", route: Route::Proprietary }, // GK106 [D14P2-30]
    Product { device: 0x11c2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 650 Ti Boost", route: Route::Proprietary }, // GK106 [GeForce GTX 650 Ti Boost]
    Product { device: 0x11c3, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 650 Ti OEM", route: Route::Proprietary }, // GK106 [GeForce GTX 650 Ti OEM]
    Product { device: 0x11c4, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 645 OEM", route: Route::Proprietary }, // GK106 [GeForce GTX 645 OEM]
    Product { device: 0x11c5, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 740", route: Route::Proprietary }, // GK106 [GeForce GT 740]
    Product { device: 0x11c6, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 650 Ti", route: Route::Proprietary }, // GK106 [GeForce GTX 650 Ti]
    Product { device: 0x11c7, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 750 Ti", route: Route::Proprietary }, // GK106 [GeForce GTX 750 Ti]
    Product { device: 0x11c8, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 650 OEM", route: Route::Proprietary }, // GK106 [GeForce GTX 650 OEM]
    Product { device: 0x11cb, subvendor: None, subdevice: None, name: "NVIDIA GeForce GT 740", route: Route::Proprietary }, // GK106 [GeForce GT 740]
    Product { device: 0x11d0, subvendor: None, subdevice: None, name: "NVIDIA GK106-INT353", route: Route::Proprietary }, // GK106 [GK106-INT353]
    Product { device: 0x11d1, subvendor: None, subdevice: None, name: "NVIDIA GK106-INT343", route: Route::Proprietary }, // GK106 [GK106-INT343]
    Product { device: 0x11d2, subvendor: None, subdevice: None, name: "NVIDIA GK106-INT232", route: Route::Proprietary }, // GK106 [GK106-INT232]
    Product { device: 0x11d3, subvendor: None, subdevice: None, name: "NVIDIA GK106-ES", route: Route::Proprietary }, // GK106 [GK106-ES]
    Product { device: 0x11e0, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 770M", route: Route::Proprietary }, // GK106M [GeForce GTX 770M]
    Product { device: 0x11e1, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 765M", route: Route::Proprietary }, // GK106M [GeForce GTX 765M]
    Product { device: 0x11e2, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 765M", route: Route::Proprietary }, // GK106M [GeForce GTX 765M]
    Product { device: 0x11e3, subvendor: None, subdevice: None, name: "NVIDIA GeForce GTX 760M", route: Route::Proprietary }, // GK106M [GeForce GTX 760M]
    Product { device: 0x11e7, subvendor: None, subdevice: None, name: "NVIDIA GK106M", route: Route::Proprietary }, // GK106M
    Product { device: 0x11fa, subvendor: None, subdevice: None, name: "NVIDIA Quadro K4000", route: Route::Proprietary }, // GK106GL [Quadro K4000]
    Product { device: 0x11fc, subvendor: None, subdevice: None, name: "NVIDIA Quadro K2100M", route: Route::Proprietary }, // GK106GLM [Quadro K2100M]
    Product { device: 0x11ff, subvendor: None, subdevice: None, name: "NVIDIA NB1Q", route: Route::Proprietary }, // GK106 [NB1Q]
];

/// Kepler GK10x chip tuples admitted from the 470.256.02 table.
///
/// Only the three `arch 0x0e` implementations with profiles in
/// `gpu::legacy_hal::chip` are admitted; GK110/GK208 tuples stay out until
/// their class-set B profiles and HAL are ported.
pub const KEPLER_CHIPS: &[ChipTuple] = &[
    ChipTuple {
        architecture: 0x0e,
        implementation: 0x04,
        soc: 0,
    },
    ChipTuple {
        architecture: 0x0e,
        implementation: 0x06,
        soc: 0,
    },
    ChipTuple {
        architecture: 0x0e,
        implementation: 0x07,
        soc: 0,
    },
];

/// The board name stock prints as `Model:` in `/proc/driver/nvidia/gpus/<bdf>/information`:
/// `rm_get_device_name` of 580.178.04 (`0x06ed6330`) [D].
///
/// It walks its own `.rodata` table (`device_names.rs`, 6,793 rows, extracted and checked by
/// `tools/generate_device_names.py`) in table order. A row of `device` with both subsystem
/// IDs 0 sets the candidate and the walk goes on; a row whose subsystem vendor and device
/// both match returns its name at once; otherwise the last candidate, or `"Unknown"`.
///
/// This is not [`product`]: that one searches the packaged product matrix
/// (`abi/hardware/product-matrix.json`), whose rows and names differ from the RM table for
/// many boards (vGPU profiles, OEM Quadro variants, Tesla M10), and keeps the CMP unlock rows.
/// Stock uses this table for the procfs name, so the two lookups stay separate.
/// Devices with no 580.178.04 row fall back to `POST_580_PRODUCTS`.
pub fn device_name(device: u16, subvendor: u16, subdevice: u16) -> &'static str {
    let mut name = None;
    for &(row_device, row_subvendor, row_subdevice, row_name) in &device_names::DEVICE_NAMES {
        if row_device != device {
            continue;
        }
        if row_subvendor == 0 && row_subdevice == 0 {
            name = Some(row_name);
        } else if row_subvendor == subvendor && row_subdevice == subdevice {
            name = Some(row_name);
            break;
        }
    }
    if let Some(name) = name
        .and_then(|index| device_names::NAMES.get(usize::from(index)))
        .copied()
    {
        return name;
    }
    if let Some(p) = POST_580_PRODUCTS.iter().find(|p| p.device == device) {
        return p.name;
    }
    // Shipping DGX Spark P4242 reports 10de:2e12 with subsystem 10de:0000 while keeping
    // pinned 580.178.04 lookup vectors (such as 0xffff:0xffff -> "Unknown") intact.
    if device == 0x2e12 && subvendor == 0x10de && subdevice == 0 {
        return "NVIDIA GB10";
    }
    "Unknown"
}

/// The `Model:` name for procfs: the Kepler overlay name, else [`device_name`].
///
/// The pinned 580.178.04 table lists GK10x boards only as legacy rows whose name pointer is
/// null, so [`device_name`] answers `"(null)"` for a listed subsystem and `"Unknown"` for any
/// other. It has to keep those answers (they are checked against the original function), so
/// the overlay is applied here.
pub fn procfs_model_name(device: u16, subvendor: u16, subdevice: u16) -> &'static str {
    match kepler_product(device) {
        Some(p) => p.name,
        None => device_name(device, subvendor, subdevice),
    }
}

/// Product listing is scope metadata, not proof the replacement can drive this GPU.
pub fn product(device: u16, subvendor: u16, subdevice: u16) -> Option<&'static Product> {
    let mut generic = None;
    // Keep the original cheap early exact match for the first device group.
    // Generic matches still fall through, since a later specific row wins.
    if device == PRODUCTS[0].device {
        for p in &PRODUCTS {
            if p.device != device {
                break;
            }
            if (p.subvendor.is_some() || p.subdevice.is_some())
                && p.subvendor.is_none_or(|v| v == subvendor)
                && p.subdevice.is_none_or(|v| v == subdevice)
            {
                return Some(p);
            }
        }
    }
    let index = &generated::PRODUCT_INDEX;
    let first = index.partition_point(|&i| PRODUCTS[usize::from(i)].device < device);
    for &i in &index[first..] {
        let p = &PRODUCTS[usize::from(i)];
        if p.device != device {
            break;
        }
        if p.subvendor.is_none() && p.subdevice.is_none() {
            generic = Some(p)
        } else if p.subvendor.is_none_or(|v| v == subvendor)
            && p.subdevice.is_none_or(|v| v == subdevice)
        {
            return Some(p);
        }
    }
    if generic.is_some() {
        return generic;
    }
    CMP_UNLOCK_PRODUCTS
        .iter()
        .chain(POST_580_PRODUCTS.iter())
        .chain(KEPLER_PRODUCTS.iter())
        .find(|p| p.device == device)
}
fn kepler_product(device: u16) -> Option<&'static Product> {
    KEPLER_PRODUCTS.iter().find(|p| p.device == device)
}

/// Returns true when `device` is in the 470.256.02-derived Kepler GK10x
/// diagnostic-only overlay (not in the pinned 580.178.04 product matrix).
pub fn is_kepler_device(device: u16) -> bool {
    kepler_product(device).is_some()
}
/// Whether probe may take an admitted device. Kepler GK10x is diagnostic-only (first open
/// returns `-EOPNOTSUPP`), so it needs both `hardware_inventory=1` and a `pci_target` that
/// names the card: with the `*` default a working driver must stay free to bind it.
pub fn claim_allowed(device: u16, inventory: bool, named: bool) -> bool {
    !is_kepler_device(device) || (inventory && named)
}

/// Whether runtime/display bring-up may activate for `device` under the
/// `experimental_kepler` opt-in gate (default `false`: fail-closed `-EOPNOTSUPP`).
pub fn kepler_runtime_allowed(device: u16, experimental_kepler: bool) -> bool {
    !is_kepler_device(device) || experimental_kepler
}

/// Original rm_is_supported_pci_device legacy blacklist. Unknown current IDs may pass.
pub fn pci_admitted(
    class: u8,
    subclass: u32,
    vendor: u16,
    device: u16,
    subvendor: u16,
    subdevice: u16,
) -> bool {
    if class != 3 || subclass & 0xfd != 0 || vendor != 0x10de || device <= 0x1f {
        return false;
    }
    if CMP_UNLOCK_PRODUCTS.iter().any(|p| p.device == device) || is_kepler_device(device) {
        return true;
    }
    let index = &generated::LEGACY_INDEX;
    let first = index.partition_point(|&i| LEGACY[usize::from(i)].device < device);
    for &i in &index[first..] {
        let r = &LEGACY[usize::from(i)];
        if r.device != device {
            break;
        }
        if r.branch != 0
            && (r.subdevice == 0 || (r.subdevice == subdevice && r.subvendor == subvendor))
        {
            return false;
        }
    }
    true
}
pub fn soc_key(boot0: u32) -> u32 {
    let a = (boot0 >> 8) & 255;
    let mut b = (boot0 >> 4) & 15;
    if a == 0x23 && b == 10 {
        b = 4
    }
    (a << 4) | b
}
/// Exact113tuple gate. Supplied booleans describe original factory slot availability;
/// no function pointers or MMIO are dereferenced by this model.
pub fn chip_dispatch(boot0: u32, boot42: u32, factory_slots: &[bool; 113]) -> Option<usize> {
    CHIPS
        .iter()
        .enumerate()
        .find(|(i, t)| {
            factory_slots[*i]
                && if t.soc == 0 {
                    boot42 != 0
                        && t.architecture == (boot42 >> 24) & 63
                        && t.implementation == (boot42 >> 20) & 15
                } else {
                    t.soc == soc_key(boot0)
                }
        })
        .map(|(i, _)| i)
}

/// Runtime chip-tuple admission: the exact 580.178.04 `CHIPS` gate plus the
/// post-580 overlay. `chip_dispatch` itself stays the untouched factory-slot
/// dispatch of the original 113-entry table.
pub fn runtime_chip_admitted(boot0: u32, boot42: u32) -> bool {
    let architecture = (boot42 >> 24) & 63;
    let implementation = (boot42 >> 20) & 15;
    let soc = soc_key(boot0);
    CHIPS
        .iter()
        .chain(POST_580_CHIPS.iter())
        .chain(KEPLER_CHIPS.iter())
        .any(|t| {
            if t.soc == 0 {
                boot42 != 0
                    && t.architecture != 0
                    && t.architecture == architecture
                    && t.implementation == implementation
            } else {
                t.soc == soc
            }
        })
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRegisters {
    pub boot0: u32,
    pub boot1: u32,
    pub boot42: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterGateError<E> {
    Read(E),
    FallenOffBus,
    UnsupportedTuple,
}
/// Implementations own mapping, barriers, endianness and access safety. This trait
/// specifies only three observed reads; no initializer or safe physical-MMIO adapter.
pub trait RegisterReader {
    type Error;
    fn read32(&mut self, offset: u32) -> Result<u32, Self::Error>;
}
pub fn read_boot_registers<M: RegisterReader>(mmio: &mut M) -> Result<BootRegisters, M::Error> {
    Ok(BootRegisters {
        boot0: mmio.read32(0)?,
        boot1: mmio.read32(4)?,
        boot42: mmio.read32(0xa00)?,
    })
}
/// Partial register gate; later legacy-architecture/GRID/virtualization gates remain outside it.
pub fn bounded_register_gate<M: RegisterReader>(
    mmio: &mut M,
    slots: &[bool; 113],
) -> Result<(BootRegisters, usize), RegisterGateError<M::Error>> {
    let r = read_boot_registers(mmio).map_err(RegisterGateError::Read)?;
    if r.boot0 & r.boot42 == u32::MAX {
        return Err(RegisterGateError::FallenOffBus);
    }
    let i = chip_dispatch(r.boot0, r.boot42, slots).ok_or(RegisterGateError::UnsupportedTuple)?;
    Ok((r, i))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareCapability {
    pub supported: bool,
    pub default_enabled: bool,
}
/// _nv031458rm; vgpu_host must be stable across the original repeated OS queries.
pub fn firmware_capability(boot42: u32, soc_display: bool, vgpu_host: bool) -> FirmwareCapability {
    let arch = (boot42 >> 24) & 63;
    let supported = soc_display || if vgpu_host { arch > 0x17 } else { arch > 0x15 };
    FirmwareCapability {
        supported,
        default_enabled: supported && !soc_display && !(arch == 0x1b && (boot42 >> 20) & 15 == 0xb),
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwarePolicy {
    pub request_firmware: bool,
    pub allow_fallback: bool,
}
/// rm_set_rm_firmware_requested + _nv031433rm core policy. None reproduces
/// early OS-unsupported return (caller state must remain unchanged).
/// force_disable and grid_override are externally recovered later wrapper predicates;
/// they are not invented virtual hardware discovery.
#[allow(clippy::too_many_arguments)]
pub fn firmware_policy(
    os_supported: bool,
    boot42: u32,
    soc_display: bool,
    vgpu_host: bool,
    registry: u32,
    global_all: bool,
    force_disable: bool,
    grid_override: bool,
) -> Option<FirmwarePolicy> {
    if !os_supported {
        return None;
    }
    let mut policy = registry;
    if policy == 0x12 && global_all {
        policy = (policy & !15) | 1
    }
    if vgpu_host {
        policy &= !0x10
    }
    let cap = firmware_capability(boot42, soc_display, vgpu_host);
    let mode = policy & 15;
    let mut request = cap.supported && (mode == 1 || (mode != 0 && cap.default_enabled));
    if force_disable {
        request = false
    } else if grid_override {
        request = mode != 0
    }
    Some(FirmwarePolicy {
        request_firmware: request,
        allow_fallback: policy & 0x10 != 0,
    })
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirmwareAcquisition {
    Monolithic,
    FirmwareClient,
    MissingRequiredFirmware,
}
/// This acquisition decision precedes actual GSP authentication/boot and later
/// initialization failure cleanup; FirmwareClient does not mean firmware started.
pub fn firmware_acquisition(
    policy: FirmwarePolicy,
    soc_display: bool,
    firmware_available: bool,
) -> FirmwareAcquisition {
    if !policy.request_firmware {
        FirmwareAcquisition::Monolithic
    } else if soc_display || firmware_available {
        FirmwareAcquisition::FirmwareClient
    } else if policy.allow_fallback {
        FirmwareAcquisition::Monolithic
    } else {
        FirmwareAcquisition::MissingRequiredFirmware
    }
}
/// Scope and unsupported operations are explicit to prevent admission being confused with driver support.
pub const REMAINING_COVERAGE: &[&str] = &[
    "No GPU initialization, BAR mapping, DMA, interrupts, reset or shutdown",
    "Legacy architecture and GRID/vGPU hardware gates after initial register reads are not modeled",
    "HAL factory construction, per-chip callbacks and MMIO write sequencing are not implemented",
    "GSP image validation, upload, bootstrap, RPC and post-init fallback are not implemented",
    "No Rust GPU execution or hardware equivalence validation; listed product rows are metadata",
];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_indexes_preserve_all_original_admission_and_product_precedence() {
        fn old_product(d: u16, v: u16, s: u16) -> Option<&'static Product> {
            let mut generic = None;
            for p in &PRODUCTS {
                if p.device != d {
                    continue;
                }
                if p.subvendor.is_none() && p.subdevice.is_none() {
                    generic = Some(p);
                } else if p.subvendor.is_none_or(|x| x == v) && p.subdevice.is_none_or(|x| x == s) {
                    return Some(p);
                }
            }
            generic
                .or_else(|| CMP_UNLOCK_PRODUCTS.iter().find(|p| p.device == d))
                .or_else(|| POST_580_PRODUCTS.iter().find(|p| p.device == d))
                .or_else(|| KEPLER_PRODUCTS.iter().find(|p| p.device == d))
        }
        fn check(d: u16, v: u16, s: u16) {
            match (product(d, v, s), old_product(d, v, s)) {
                (Some(a), Some(b)) => {
                    // The unlocked fallback is a const slice, so identical
                    // promoted values need not have pointer identity across
                    // call sites in debug builds. Compare every public field.
                    assert_eq!(
                        (a.device, a.subvendor, a.subdevice, a.name, a.route),
                        (b.device, b.subvendor, b.subdevice, b.name, b.route),
                        "device {d:#x}"
                    );
                    if PRODUCTS.iter().any(|p| core::ptr::eq(p, b)) {
                        assert!(core::ptr::eq(a, b), "source row precedence {d:#x}");
                    }
                }
                (None, None) => {}
                _ => panic!("product mismatch {d:#x}"),
            }
            let old = d > 0x1f
                && (CMP_UNLOCK_PRODUCTS.iter().any(|p| p.device == d)
                    || KEPLER_PRODUCTS.iter().any(|p| p.device == d)
                    || !LEGACY.iter().any(|r| {
                        r.device == d
                            && r.branch != 0
                            && (r.subdevice == 0 || (r.subdevice == s && r.subvendor == v))
                    }));
            assert_eq!(pci_admitted(3, 2, 0x10de, d, v, s), old);
        }
        for d in 0..=u16::MAX {
            check(d, 0, 0);
            check(d, 0xffff, 0xffff);
        }
        for p in &PRODUCTS {
            check(p.device, p.subvendor.unwrap_or(0), p.subdevice.unwrap_or(0));
        }
        for r in &LEGACY {
            check(r.device, r.subvendor, r.subdevice);
        }
    }

    #[test]
    fn matrix_specificity_and_scope() {
        assert_eq!(PRODUCTS.len(), 1129);
        for p in &PRODUCTS {
            let got =
                product(p.device, p.subvendor.unwrap_or(0), p.subdevice.unwrap_or(0)).unwrap();
            if p.subvendor.is_some() && p.subdevice.is_some() {
                assert_eq!(got.name, p.name)
            }
        }
        assert_eq!(
            product(0x1db5, 0x10de, 0x1249).unwrap().name,
            "Tesla V100-SXM2-32GB"
        );
        let rtx3050m = product(0x25a2, 0x1028, 0x0b19).unwrap();
        assert_eq!(rtx3050m.name, "NVIDIA GeForce RTX 3050 Laptop GPU");
        assert_eq!(rtx3050m.route, Route::BothGsp);
        assert!(pci_admitted(3, 2, 0x10de, 0x25a2, 0x1028, 0x0b19));
        assert!(product(0xffff, 0, 0).is_none());
    }
    #[test]
    fn tesla_m10_is_listed() {
        let card = product(0x13bd, 0x10de, 0x1160).expect("Tesla M10 product entry");
        assert_eq!(card.name, "Tesla M10"); // as stock 580.196.07 answers
        assert_eq!(card.route, Route::Proprietary);
        assert!(product(0x13bd, 0x10de, 0xffff).is_none());
        assert!(pci_admitted(3, 2, 0x10de, 0x13bd, 0x10de, 0x1160));
    }
    #[test]
    fn blacklist_and_class() {
        assert!(!pci_admitted(3, 2, 0x10de, 0x20, 0, 0));
        assert!(!pci_admitted(2, 2, 0x10de, 0x1db5, 0, 0));
        assert!(!pci_admitted(3, 1, 0x10de, 0x1db5, 0, 0));
        assert!(!pci_admitted(3, 2, 1, 0x1db5, 0, 0));
        assert!(pci_admitted(3, 2, 0x10de, 0x1db5, 0x10de, 0x1249));
        // Representative Maxwell (GM200), Pascal (GP100), Volta (GV100), Turing (TU102),
        // Ampere (GA100/GA102), Ada (AD102), Hopper (GH100), Blackwell (GB100/GB202) IDs
        // are cleanly admitted for both VGA (subclass 0) and 3D controller (subclass 2).
        for (subclass, device) in [
            (0u32, 0x17c8u16), // GM200
            (2, 0x15f8),       // GP100
            (2, 0x1db5),       // GV100
            (0, 0x1e04),       // TU102
            (2, 0x20b0),       // GA100
            (0, 0x2204),       // GA102
            (2, 0x25a2),       // GA107M (RTX 3050 Mobile, 3D controller)
            (0, 0x2684),       // AD102
            (2, 0x2330),       // GH100
            (2, 0x2900),       // GB100
            (0, 0x2b85),       // GB202
        ] {
            assert!(
                pci_admitted(3, subclass, 0x10de, device, 0x10de, 0),
                "expected Maxwell-Blackwell device {device:#x} (subclass {subclass}) to be admitted"
            );
        }
    }
    #[test]
    fn tuples_require_factory() {
        for (i, t) in CHIPS.iter().enumerate() {
            let boot42 = (t.architecture << 24) | (t.implementation << 20);
            let boot0 = ((t.soc >> 4) << 8) | ((t.soc & 15) << 4);
            let mut slots = [false; 113];
            assert_eq!(chip_dispatch(boot0, boot42, &slots), None);
            slots[i] = true;
            assert_eq!(
                chip_dispatch(boot0, boot42, &slots),
                if t.soc == 0 && boot42 == 0 {
                    None
                } else {
                    Some(i)
                }
            );
        }
    }
    #[test]
    fn policy_boundaries() {
        for arch in 0..64 {
            for soc in [false, true] {
                for vgpu in [false, true] {
                    let c = firmware_capability(arch << 24, soc, vgpu);
                    assert_eq!(c.supported, soc || arch > if vgpu { 23 } else { 21 });
                    for mode in 0..16 {
                        let p = firmware_policy(
                            true,
                            arch << 24,
                            soc,
                            vgpu,
                            0x10 | mode,
                            false,
                            false,
                            false,
                        )
                        .unwrap();
                        assert_eq!(p.allow_fallback, !vgpu);
                        assert_eq!(
                            p.request_firmware,
                            c.supported && (mode == 1 || (mode != 0 && c.default_enabled))
                        );
                    }
                }
            }
        }
        assert!(!firmware_capability(0x1bb00000, false, false).default_enabled);
        assert_eq!(
            firmware_policy(false, 0, false, false, 0, true, false, false),
            None
        );
    }
    #[test]
    fn firmware_fallback() {
        use FirmwareAcquisition::*;
        for allow in [false, true] {
            let p = FirmwarePolicy {
                request_firmware: true,
                allow_fallback: allow,
            };
            assert_eq!(
                firmware_acquisition(p, false, false),
                if allow {
                    Monolithic
                } else {
                    MissingRequiredFirmware
                }
            );
            assert_eq!(firmware_acquisition(p, false, true), FirmwareClient);
            assert_eq!(firmware_acquisition(p, true, false), FirmwareClient);
        }
    }
    #[test]
    fn wrapper_overrides() {
        let normal =
            firmware_policy(true, 0x16000000, false, false, 0x12, false, false, false).unwrap();
        assert!(normal.request_firmware && normal.allow_fallback);
        let default_disabled =
            firmware_policy(true, 0x1bb00000, false, false, 0x12, false, false, false).unwrap();
        assert!(!default_disabled.request_firmware);
        assert!(
            firmware_policy(true, 0x1bb00000, false, false, 0x12, true, false, false)
                .unwrap()
                .request_firmware
        );
        assert!(
            !firmware_policy(true, 0x18000000, false, true, 0x11, false, false, false)
                .unwrap()
                .allow_fallback
        );
        assert!(
            !firmware_policy(true, 0x18000000, false, false, 1, false, true, true)
                .unwrap()
                .request_firmware
        );
        assert!(
            firmware_policy(true, 0, false, false, 1, false, false, true)
                .unwrap()
                .request_firmware
        );
    }
    struct Mock {
        values: [u32; 3],
        n: usize,
    }
    impl RegisterReader for Mock {
        type Error = ();
        fn read32(&mut self, o: u32) -> Result<u32, ()> {
            assert_eq!(o, [0, 4, 0xa00][self.n]);
            let v = self.values[self.n];
            self.n += 1;
            Ok(v)
        }
    }
    #[test]
    fn register_order_and_rejection() {
        let mut m = Mock {
            values: [u32::MAX, 0, u32::MAX],
            n: 0,
        };
        assert_eq!(
            bounded_register_gate(&mut m, &[true; 113]),
            Err(RegisterGateError::FallenOffBus)
        );
        let mut m = Mock {
            values: [0, 0, 0],
            n: 0,
        };
        assert_eq!(
            bounded_register_gate(&mut m, &[false; 113]),
            Err(RegisterGateError::UnsupportedTuple)
        );
    }
    #[test]
    fn cmp_mining_cards_admitted_and_named() {
        // Headless Pascal P10x mining SKUs + Volta/Turing/Ampere CMP SKUs (#172).
        for device in [
            0x15c2u16, 0x1c07u16, 0x1c09u16, 0x1b87u16, 0x1b07u16, 0x1db8u16, 0x1d84u16, 0x20b9u16,
            0x20c2u16, 0x2082u16, 0x2189u16, 0x1f0cu16, 0x1f0bu16, 0x1e09u16, 0x220au16, 0x220cu16,
            0x220du16,
        ] {
            assert!(
                pci_admitted(3, 2, 0x10de, device, 0x10de, 0),
                "expected mining/CMP card {device:#x} (3D controller) to be admitted"
            );
            assert!(
                product(device, 0, 0).is_some(),
                "expected mining/CMP card {device:#x} to resolve a product name"
            );
        }
        assert_eq!(
            product(0x15c2, 0, 0).map(|p| p.name),
            Some("NVIDIA CMP 100-100 (GP100 Unlocked)")
        );
        assert_eq!(
            product(0x20b9, 0, 0).map(|p| p.name),
            Some("NVIDIA CMP 170HX (GA100 Unlocked)")
        );
        assert_eq!(
            product(0x20c2, 0, 0).map(|p| p.name),
            Some("NVIDIA CMP 170HX 8GB (GA100 Unlocked)")
        );
        assert_eq!(
            product(0x2082, 0, 0).map(|p| p.name),
            Some("NVIDIA CMP 170HX 10GB (GA100 Unlocked)")
        );
    }
    #[test]
    fn p102_100_unlocked_without_touching_580_fixtures() {
        let card = product(0x1b07, 0, 0).expect("P102-100 product entry");
        assert_eq!(card.name, "NVIDIA P102-100 (GP102 Unlocked)");
        assert_eq!(card.route, Route::Proprietary);
        assert!(pci_admitted(3, 0, 0x10de, 0x1b07, 0, 0));
        assert!(pci_admitted(3, 2, 0x10de, 0x1b07, 0x10de, 0));
        // The entry is unlocked from CMP_UNLOCK_PRODUCTS, not from the pinned product matrix.
        assert!(!PRODUCTS.iter().any(|p| p.device == 0x1b07));
    }
    #[test]
    fn cmp_100_200_pci_id_unlocked() {
        // CMP 100-200 (0x1d83, GV100, 6 GB HBM2) is not in the pinned 580.178.04 product
        // matrix or its legacy blacklist; without the entry the probe ends in -ENODEV.
        let card = product(0x1d83, 0x10de, 0x12b5).expect("CMP 100-200 product entry");
        assert_eq!(card.name, "NVIDIA CMP 100-200 (GV100 Unlocked)");
        assert_eq!(card.route, Route::Proprietary);
        assert!(pci_admitted(3, 2, 0x10de, 0x1d83, 0x10de, 0x12b5));
        assert!(!PRODUCTS.iter().any(|p| p.device == 0x1d83));
        assert!(!LEGACY.iter().any(|r| r.device == 0x1d83));
        assert_eq!(
            CMP_UNLOCK_PRODUCTS
                .iter()
                .filter(|p| p.device == 0x1d83)
                .count(),
            1
        );
    }
    #[test]
    fn tu102_quadro_products_and_names() {
        // Quadro RTX 6000 (10de:1e30) as in the TU102 VFIO guest: subsystem 10de:12ba has no
        // specific row and falls back to the generic product; the 8000 rows match subsystem
        // 0x129e; TITAN RTX (1e02) is the third TU102 workstation/consumer product.
        let rtx6000 = product(0x1e30, 0x10de, 0x12ba).expect("Quadro RTX 6000");
        assert_eq!(rtx6000.name, "Quadro RTX 6000");
        assert_eq!(rtx6000.route, Route::BothGsp);
        assert!(pci_admitted(3, 0, 0x10de, 0x1e30, 0x10de, 0x12ba));
        let rtx8000 = product(0x1e30, 0x10de, 0x129e).expect("Quadro RTX 8000");
        assert_eq!(rtx8000.name, "Quadro RTX 8000");
        assert_eq!(rtx8000.route, Route::BothGsp);
        let rtx6000_1e36 = product(0x1e36, 0x10de, 0).expect("Quadro RTX 6000 (1e36)");
        assert_eq!(rtx6000_1e36.name, "Quadro RTX 6000");
        let titan = product(0x1e02, 0x10de, 0).expect("TITAN RTX");
        assert_eq!(titan.name, "NVIDIA TITAN RTX");
        assert_eq!(titan.route, Route::BothGsp);

        // RM procfs names from the stock device_names table for the same boards.
        assert_eq!(device_name(0x1e30, 0x10de, 0x12ba), "Quadro RTX 6000");
        assert_eq!(device_name(0x1e30, 0x10de, 0x129e), "Quadro RTX 8000");
        assert_eq!(device_name(0x1e02, 0x10de, 0), "NVIDIA TITAN RTX");

        // TU102 is a real discrete chip tuple (architecture 0x16, implementation 2).
        assert!(CHIPS
            .iter()
            .any(|c| c.architecture == 0x16 && c.implementation == 2 && c.soc == 0));
    }

    #[test]
    fn tesla_t10_pci_id_admitted() {
        // 10de:1e37 TU102GL Tesla T10 16GB: not in the pinned product matrix or legacy blacklist.
        for subdevice in [0x1304u16, 0x1370, 0] {
            let card = product(0x1e37, 0x10de, subdevice).expect("Tesla T10 product entry");
            assert_eq!(card.name, "NVIDIA Tesla T10 16GB");
            assert_eq!(card.route, Route::BothGsp);
            assert!(pci_admitted(3, 2, 0x10de, 0x1e37, 0x10de, subdevice));
        }
        assert!(!PRODUCTS.iter().any(|p| p.device == 0x1e37));
        assert!(!LEGACY.iter().any(|r| r.device == 0x1e37));
        assert_eq!(
            CMP_UNLOCK_PRODUCTS
                .iter()
                .filter(|p| p.device == 0x1e37)
                .count(),
            1
        );
    }
    #[test]
    fn cmp_100_210_both_pci_ids_unlocked() {
        // #399: CMP 100-210 ships under two PCI IDs, 0x1d84 and 0x1df4 (12 GB, 3 HBM2 stacks).
        // Neither is in the pinned 580.178.04 product matrix or its legacy blacklist.
        for device in [0x1d84u16, 0x1df4u16] {
            let card = product(device, 0x10de, 0).expect("CMP 100-210 product entry");
            assert_eq!(card.name, "NVIDIA CMP 100-210 (GV100 Unlocked)");
            assert_eq!(card.route, Route::Proprietary);
            assert!(pci_admitted(3, 2, 0x10de, device, 0x10de, 0));
            assert!(!PRODUCTS.iter().any(|p| p.device == device));
            assert!(!LEGACY.iter().any(|r| r.device == device));
            assert_eq!(
                CMP_UNLOCK_PRODUCTS
                    .iter()
                    .filter(|p| p.device == device)
                    .count(),
                1
            );
        }
    }
    #[test]
    fn post_580_rtx_5060_overlay_without_touching_580_fixtures() {
        let card = product(0x2f06, 0x1b4c, 0x2294).expect("RTX 5060 product entry");
        assert_eq!(card.name, "NVIDIA GeForce RTX 5060");
        assert_eq!(card.route, Route::OpenOnly);
        assert_eq!(product(0x2f06, 0, 0).unwrap().name, card.name);
        assert_eq!(device_name(0x2f06, 0x1b4c, 0x2294), card.name);
        assert_eq!(device_name(0x2f06, 0, 0), card.name);
        assert!(pci_admitted(3, 2, 0x10de, 0x2f06, 0x1b4c, 0x2294));
        assert!(!PRODUCTS.iter().any(|p| p.device == 0x2f06));
        assert!(!CHIPS
            .iter()
            .any(|t| { t.soc == 0 && t.architecture == 0x1b && t.implementation == 0x0a }));
        let boot42 = (0x1b << 24) | (0x0a << 20);
        assert!(runtime_chip_admitted(0, boot42));
        assert_eq!(chip_dispatch(0, boot42, &[true; 113]), None);
    }

    #[test]
    fn gb10_dgx_spark_subsystem_zero_admitted() {
        // Shipping DGX Spark GB10 reports PCI ID 10de:2e12 with subsystem 10de:0000.
        let spark = product(0x2e12, 0x10de, 0x0000).expect("GB10 subsystem 0x0000 fallback");
        assert_eq!(spark.name, "NVIDIA GB10");
        assert_eq!(spark.route, Route::OpenOnly);
        assert_eq!(device_name(0x2e12, 0x10de, 0), "NVIDIA GB10");
        assert!(pci_admitted(3, 0, 0x10de, 0x2e12, 0x10de, 0x0000));
        // The pinned 10de:21ec row still takes precedence when matched.
        let matrix = product(0x2e12, 0x10de, 0x21ec).expect("GB10 matrix row");
        assert_eq!(matrix.name, "NVIDIA GB10");
        assert_eq!(matrix.route, Route::OpenOnly);
    }

    #[test]
    fn kepler_gk10x_products_and_tuples_are_admitted_from_470_overlay() {
        // NVS 510 (GK107, 10de:0ffd) is the bring-up target; 580 lists it in
        // LEGACY with branch 8 and omits it from both the product matrix and
        // the chip tuple table.
        let nvs510 = product(0x0ffd, 0x103c, 0x0967).expect("NVS 510 product entry");
        assert_eq!(nvs510.name, "NVIDIA NVS 510");
        assert_eq!(nvs510.route, Route::Proprietary);
        assert!(!PRODUCTS.iter().any(|p| p.device == 0x0ffd));
        assert!(LEGACY.iter().any(|r| r.device == 0x0ffd && r.branch == 8));
        assert!(pci_admitted(3, 0, 0x10de, 0x0ffd, 0x103c, 0x0967));
        // Another representative GK107 and a GK104 entry from the same list.
        assert_eq!(
            product(0x0ffd, 0, 0).map(|p| p.name),
            Some("NVIDIA NVS 510")
        );
        assert_eq!(
            product(0x1184, 0, 0).map(|p| p.name),
            Some("NVIDIA GeForce GTX 770")
        );
        assert_eq!(KEPLER_PRODUCTS.len(), 131);
        assert!(!kepler_runtime_allowed(0x11b4, false));
        assert!(kepler_runtime_allowed(0x11b4, true));
        assert!(kepler_runtime_allowed(0x1db6, false));
        // The 470 GK10x tuples are admitted, while unrelated Kepler tuples
        // (GK110/GK208) remain outside the GK10x profile set.
        for implementation in [0x04u32, 0x06, 0x07] {
            let boot42 = (0x0e << 24) | (implementation << 20);
            assert!(runtime_chip_admitted(0, boot42), "impl {implementation:#x}");
            assert!(!CHIPS.iter().any(|t| {
                t.soc == 0 && t.architecture == 0x0e && t.implementation == implementation
            }));
        }
        assert!(!runtime_chip_admitted(0, 0x0f << 24));
        assert!(!runtime_chip_admitted(0, (0x10 << 24) | (0x08 << 20)));
        assert!(!KEPLER_CHIPS.iter().any(|t| t.architecture != 0x0e));
    }

    #[test]
    fn kepler_procfs_model_uses_the_overlay_name() {
        // An exact legacy row and a subsystem the 580 table does not list.
        assert_eq!(device_name(0x0ffd, 0x103c, 0x0967), "(null)");
        assert_eq!(device_name(0x0ffd, 0xffff, 0xffff), "Unknown");
        for (subvendor, subdevice) in [(0x103c, 0x0967), (0xffff, 0xffff)] {
            assert_eq!(
                procfs_model_name(0x0ffd, subvendor, subdevice),
                "NVIDIA NVS 510"
            );
        }
        // The overlay never hides a real 580 name.
        for &(device, subvendor, subdevice, _) in &device_names::DEVICE_NAMES {
            if is_kepler_device(device) {
                assert_eq!(device_name(device, subvendor, subdevice), "(null)");
            } else {
                assert_eq!(
                    procfs_model_name(device, subvendor, subdevice),
                    device_name(device, subvendor, subdevice)
                );
            }
        }
    }
    #[test]
    fn kepler_is_claimed_only_when_named_with_inventory() {
        const NVS_510: u16 = 0x0ffd;
        const V100_SXM2: u16 = 0x1db1;
        for (inventory, named) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(
                super::claim_allowed(NVS_510, inventory, named),
                inventory && named
            );
            assert!(super::claim_allowed(V100_SXM2, inventory, named));
        }
    }
}
