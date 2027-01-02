//! Info-list entries NVIDIA's kernel-side (CPU) RM answers itself for a GPU run by GSP-RM, where nvdriver otherwise
//! passes GSP-RM's answer through. The rules below are the same in 580.178.04 and 615.71.09 (`kern_bus_ctrl.c`
//! `getBusInfos` and `subdevice_ctrl_gpu_kernel.c` `getGpuInfos` of both tags), except that 580's DMABUF_CAPABILITY
//! also requires APM (Ampere Protected Memory) to be off; nvdriver never boots a GPU in that mode.
//!
//! `NV2080_CTRL_CMD_BUS_GET_INFO(_V2)` (kern_bus_ctrl.c `getBusInfos`): only the PCIe error counters, ASLM status and
//! gen info go to GSP-RM (`kbusSendBusInfo`); the link capabilities come from config space through
//! `kbifControlGetPCIEInfo` (kernel_bif.c), and the DMA flags from the kernel-side BIF and DMA objects:
//! * `PCIE_GPU_LINK_CAPS` (3): the GPU's PCIe Link Capabilities register (`kbifGetGpuLinkCapabilities`);
//! * `PCIE_ROOT_LINK_CAPS` (4) and, without a BR03/BR04, `PCIE_DOWNSTREAM_LINK_CAPS` (6): the root port's
//!   (`gpuClData.rootPort`, `objClFindRootPort`);
//! * `PCIE_UPSTREAM_LINK_CAPS` (5) and `PCIE_BOARD_LINK_CAPS` (0x16): the GPU's, unless the board has several GPUs
//!   behind a switch (`_doesBoardHaveMultipleGpusAndSwitch`);
//! * `PCIE_GPU_LINK_CTRL_STATUS` (7), `PCIE_UPSTREAM_LINK_CTRL_STATUS` (9) and `PCIE_BOARD_LINK_CTRL_STATUS` (0x17):
//!   the GPU's PCIe Link Control/Status (`PCI_EXP_LNKCTL | (PCI_EXP_LNKSTA << 16)`, `kbifGetGpuLinkControlStatus`);
//! * `PCIE_ROOT_LINK_CTRL_STATUS` (8) and, without a BR03/BR04, `PCIE_DOWNSTREAM_LINK_CTRL_STATUS` (0xa):
//!   the root port's PCIe Link Control/Status (`clPcieReadPortConfigReg(..., CL_PCIE_LINK_CTRL_STATUS)`).
//! * `COHERENT_DMA_FLAGS` (0xb): CTXDMA (bit 0) when `kbifInitDmaCaps` gave `BIF_DMA_CAPS_SNOOP_CTXDMA`, which it
//!   does for an IO-coherent chipset (`PDB_PROP_CL_IS_CHIPSET_IO_COHERENT`, true from the OBJCL constructor
//!   (chipset.c) and cleared only for Tegra SoCs), and GPUGART (bit 2) when `dmaInitGart_GM107` then gave
//!   `DMA_GPU_GART_CAPS_SNOOP`: 5 on a PCIe host;
//! * `NONCOHERENT_DMA_FLAGS` (0xc): CTXDMA and GPUGART unconditionally (`BIF_DMA_CAPS_NOSNOOP_CTXDMA`,
//!   `DMA_GPU_GART_CAPS_NOSNOOP`): 5;
//! * `GPU_GART_SIZE` and `GPU_GART_SIZE_HI` (0xd and 0x32): the GMMU virtual address space in MiB, low word first.
//!
//! `NV2080_CTRL_CMD_GPU_GET_INFO_V2` (subdevice_ctrl_gpu_kernel.c `getGpuInfos`): `DMABUF_CAPABILITY` (0x3d) is YES
//! when `osDmabufIsSupported()` (`CONFIG_DMA_SHARED_BUFFER`; nvidia_rs always builds its dma-buf exporter, so the
//! kernel has it) and the CPU is not ppc64le; `GPU_CXL_DEVICE` (0x48, added in 620) is NO (0) on PCIe GPUs.
//! `COMPR_BIT_BACKING_COPY_TYPE` (0x45) is PHYSICAL (0) unless the GPU is virtual or the kernel-side memory manager
//! has `bUseVirtualCopyOnSuspend`, which its HAL init (`g_mem_mgr_nvoc.c`, PF_KERNEL_ONLY branch, the same in 580.178.04
//! and 620.85.02) clears for TU10x, GA100, GA10x and AD10x. GSP-RM's own answer is VIRTUAL (1) on GA102 (stock
//! 620.85.02 answered 0 on an RTX 3090 [O]), so the CPU-RM's answer wins on those families; other families keep
//! GSP-RM's.

use super::bar0_poll::is_pri_fault_word;
use super::chip_arch::{ArchFamily, MmuFormat};

/// The registers the CPU-RM reads from PCI config space for the link-capability and
/// link-control/status indices (`kbifControlGetPCIEInfo`, `kernel_bif.c:1256-1312, 1583-1675`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkCaps {
    /// The GPU's PCIe Link Capabilities register (`PCI_EXP_LNKCAP`).
    pub gpu: u32,
    /// The root port's above the GPU (0 without one).
    pub root: u32,
    /// The GPU's PCIe Link Control/Status (`PCI_EXP_LNKCTL | (PCI_EXP_LNKSTA << 16)`).
    pub gpu_ctrl_status: u32,
    /// The root port's PCIe Link Control/Status (0 without one).
    pub root_ctrl_status: u32,
    /// The GPU's Linux interrupt number (`pci_dev.irq`), not a register.
    pub irq: u32,
    /// GM107..GV100 only: the BAR0 words behind `PCIE_GEN_INFO` (`0x2d`).
    pub gen_regs: Option<PcieGenRegs>,
}

/// The BAR0 words stock reads for `PCIE_GEN_INFO` on GM107..GV100: `_nv017502rm` (`0x88610`, the FUSE word) and
/// `_nv017281rm` (the same two and `0x8c1c0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieGenRegs {
    /// `0x88610`: Gen2 capable (bit 0), Gen3 capable (bit 12).
    pub strap: u32,
    /// FUSE `0x21250`: bit 0 set takes Gen3 away (`_nv017821rm`).
    pub fuse: u32,
    /// `0x8c1c0`: stock reads bits 23:20 and writes back what it read there.
    pub speed_cap: u32,
}

impl PcieGenRegs {
    /// `None` for a chip other than GM107..GV100, and for a word that cannot be read (failed read, all ones, PRI
    /// error).
    pub fn read_with(
        family: Option<ArchFamily>,
        mut rd: impl FnMut(u32) -> Option<u32>,
    ) -> Option<Self> {
        if !matches!(
            family,
            Some(
                ArchFamily::Maxwell1
                    | ArchFamily::Maxwell2
                    | ArchFamily::Pascal
                    | ArchFamily::Volta
            )
        ) {
            return None;
        }
        let mut word = |off| rd(off).filter(|&v| !is_pri_fault_word(v));
        Some(Self {
            strap: word(0x8_8610)?,
            fuse: word(0x2_1250)?,
            speed_cap: word(0x8_c1c0)?,
        })
    }

    /// Stock's `(GPU_GEN, GEN)` codes (0 = Gen1) for a GPU with the Gen3 strap and a clear FUSE bit
    /// (`_nv017513rm`, `_nv017281rm`); `None` otherwise, where stock's GPU_GEN takes a branch not read here.
    /// The host bridge, registry and object flags that lower stock's GEN further are not read (stock divergence
    /// SD-206).
    pub const fn stock_gen(self) -> Option<(u32, u32)> {
        if self.strap & (1 << 12) == 0 || self.fuse & 1 != 0 {
            return None;
        }
        let gen_code = match (self.speed_cap >> 20) & 0xf {
            0 => 2,
            1 => self.strap & 1,
            _ => 0,
        };
        Some((2, gen_code))
    }
}

/// `NV_PCFG` + `NV_XVE_LINK_CAPABILITIES` (`0x84`): the GPU's PCIe Link Capabilities in the BAR0 mirror of its own
/// config space (`DEVICE_BASE(NV_PCFG)` = `0x88000`).
pub const NV_PCFG_LINK_CAPS: u32 = 0x8_8084;
/// `NV_PCFG` + `NV_XVE_LINK_CONTROL_STATUS` (`0x88`): Link Control in bits 15:0, Link Status in bits 31:16.
pub const NV_PCFG_LINK_CONTROL_STATUS: u32 = 0x8_8088;

impl LinkCaps {
    /// The GPU's own Link Capabilities and Link Control/Status taken from the BAR0 `NV_PCFG` mirror, the registers
    /// stock's pre-GSP RM reads for them: `kbifGetGpuLinkCapabilities` and `kbifGetGpuLinkControlStatus`
    /// (`kernel_bif.c`) read through `GPU_BUS_CFG_RD32`, which is `gpuReadBusConfigReg_GM107`
    /// (`kern_gpu_gm107.c`): `GPU_REG_RD32(DEVICE_BASE(NV_PCFG) + index)`. The live link is in Link Status: the speed
    /// in bits 19:16 and the width in bits 25:20 of the word.
    ///
    /// Both words must be readable (not a PRI error or all ones) and name a speed of Gen1..Gen6 and, for the status, a
    /// width of at least one lane. Otherwise `self`, read from PCI config space, is kept unchanged. The root port's
    /// words stay the config-space ones: stock reads those with OS config cycles too (`clPcieReadPortConfigReg`).
    pub fn with_pcfg_mirror(self, mut rd: impl FnMut(u32) -> Option<u32>) -> Self {
        let readable = |v: u32| !is_pri_fault_word(v);
        let caps = rd(NV_PCFG_LINK_CAPS)
            .filter(|&v| readable(v) && (1..=6).contains(&(v & 0xf)) && (v >> 4) & 0x3f != 0);
        let status = rd(NV_PCFG_LINK_CONTROL_STATUS).filter(|&v| {
            readable(v) && (1..=6).contains(&((v >> 16) & 0xf)) && (v >> 20) & 0x3f != 0
        });
        match (caps, status) {
            (Some(gpu), Some(gpu_ctrl_status)) => Self {
                gpu,
                gpu_ctrl_status,
                ..self
            },
            _ => self,
        }
    }
}

pub const BUS_INFO_INDEX_INTLINE: u32 = 0x01;
pub const BUS_INFO_INDEX_PCIE_GPU_LINK_CAPS: u32 = 0x03;
pub const BUS_INFO_INDEX_PCIE_ROOT_LINK_CAPS: u32 = 0x04;
pub const BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CAPS: u32 = 0x05;
pub const BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CAPS: u32 = 0x06;
pub const BUS_INFO_INDEX_PCIE_GPU_LINK_CTRL_STATUS: u32 = 0x07;
pub const BUS_INFO_INDEX_PCIE_ROOT_LINK_CTRL_STATUS: u32 = 0x08;
pub const BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CTRL_STATUS: u32 = 0x09;
pub const BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CTRL_STATUS: u32 = 0x0a;
pub const BUS_INFO_INDEX_COHERENT_DMA_FLAGS: u32 = 0x0b;
pub const BUS_INFO_INDEX_NONCOHERENT_DMA_FLAGS: u32 = 0x0c;
pub const BUS_INFO_INDEX_GPU_GART_SIZE: u32 = 0x0d;
pub const BUS_INFO_INDEX_GPU_GART_SIZE_HI: u32 = 0x32;
pub const BUS_INFO_INDEX_PCIE_BOARD_LINK_CAPS: u32 = 0x16;
pub const BUS_INFO_INDEX_PCIE_BOARD_LINK_CTRL_STATUS: u32 = 0x17;
pub const GPU_INFO_INDEX_DMABUF_CAPABILITY: u32 = 0x3d;
pub const GPU_INFO_INDEX_COMPR_BIT_BACKING_COPY_TYPE: u32 = 0x45;
pub const GPU_INFO_INDEX_GPU_CXL_DEVICE: u32 = 0x48;

/// CTXDMA (0:0) | GPUGART (2:2)
const DMA_FLAGS_CTXDMA_GPUGART: u32 = 0x5;

/// Whether a bus-info index needs [`LinkCaps`].
pub const fn bus_info_needs_link_caps(index: u32) -> bool {
    matches!(
        index,
        BUS_INFO_INDEX_INTLINE
            | BUS_INFO_INDEX_PCIE_GPU_LINK_CAPS
            | BUS_INFO_INDEX_PCIE_ROOT_LINK_CAPS
            | BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CAPS
            | BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CAPS
            | BUS_INFO_INDEX_PCIE_GPU_LINK_CTRL_STATUS
            | BUS_INFO_INDEX_PCIE_ROOT_LINK_CTRL_STATUS
            | BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CTRL_STATUS
            | BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CTRL_STATUS
            | BUS_INFO_INDEX_PCIE_BOARD_LINK_CAPS
            | BUS_INFO_INDEX_PCIE_BOARD_LINK_CTRL_STATUS
    )
}

/// The CPU-RM's own answer for a bus-info index of a single-GPU PCIe board without BR03/BR04 on an IO-coherent
/// (non-Tegra) host; `None` for an index whose answer is GSP-RM's.
pub const fn bus_info(index: u32, caps: LinkCaps) -> Option<u32> {
    match index {
        // `pGpu->busInfo.IntLine` (kern_bus_ctrl.c `getBusInfos`); GSP-RM does not know the host's number.
        BUS_INFO_INDEX_INTLINE => Some(caps.irq),
        BUS_INFO_INDEX_PCIE_GPU_LINK_CAPS
        | BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CAPS
        | BUS_INFO_INDEX_PCIE_BOARD_LINK_CAPS => Some(caps.gpu),
        BUS_INFO_INDEX_PCIE_ROOT_LINK_CAPS | BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CAPS => {
            Some(caps.root)
        }
        BUS_INFO_INDEX_PCIE_GPU_LINK_CTRL_STATUS
        | BUS_INFO_INDEX_PCIE_UPSTREAM_LINK_CTRL_STATUS
        | BUS_INFO_INDEX_PCIE_BOARD_LINK_CTRL_STATUS => Some(caps.gpu_ctrl_status),
        BUS_INFO_INDEX_PCIE_ROOT_LINK_CTRL_STATUS
        | BUS_INFO_INDEX_PCIE_DOWNSTREAM_LINK_CTRL_STATUS => Some(caps.root_ctrl_status),
        BUS_INFO_INDEX_COHERENT_DMA_FLAGS | BUS_INFO_INDEX_NONCOHERENT_DMA_FLAGS => {
            Some(DMA_FLAGS_CTXDMA_GPUGART)
        }
        _ => None,
    }
}

/// `_nv029319rm` shifts the maximum GMMU VA size in bytes right by 20 or 52 for
/// these entries. The bus aperture and installed memory sizes are independent of it.
pub const fn bus_gart_info(index: u32, family: Option<ArchFamily>) -> Option<u32> {
    let Some(family) = family else { return None };
    let bits = match family.mmu_format() {
        // `_nv029319rm` shifts the maximum GMMU VA size right by 20 for a
        // 40-bit VA.  Kepler is 40-bit (`num_va_bits_kepler` = 0x28 in the
        // 470.256.02 UVM), the same width as Maxwell's.
        MmuFormat::Ver1 => 40,
        MmuFormat::Ver2 => 49,
        MmuFormat::Ver3 => 57,
    };
    let mib = 1u64 << (bits - 20);
    match index {
        BUS_INFO_INDEX_GPU_GART_SIZE => Some(mib as u32),
        BUS_INFO_INDEX_GPU_GART_SIZE_HI => Some((mib >> 32) as u32),
        _ => None,
    }
}

/// The CPU-RM's own answer for a GPU-info index; `None` for one whose answer is GSP-RM's.
pub const fn gpu_info(index: u32, family: Option<ArchFamily>) -> Option<u32> {
    match index {
        GPU_INFO_INDEX_DMABUF_CAPABILITY => Some(1),
        GPU_INFO_INDEX_GPU_CXL_DEVICE => Some(0),
        // `getGpuInfos`: `!IS_VIRTUAL && !bUseVirtualCopyOnSuspend` -> COMP_BIT_BACKING_COPY_TYPE_PHYSICAL (0).
        GPU_INFO_INDEX_COMPR_BIT_BACKING_COPY_TYPE => match family {
            Some(ArchFamily::Turing | ArchFamily::Ampere | ArchFamily::Ada) => Some(0),
            _ => None,
        },
        _ => None,
    }
}

fn put(entry: &mut [u8], v: u32) {
    crate::le::idx::put_u32(entry, 4, v);
}

/// Rewrites the `{ index, data }` entries (8 bytes each, from `at`) of an info list whose answer is the CPU-RM's;
/// `caps` is asked for at most once, when an entry needs it.
pub fn patch_bus_info_list(
    list: &mut [u8],
    at: usize,
    count: usize,
    family: Option<ArchFamily>,
    mut caps: impl FnMut() -> LinkCaps,
) {
    let mut read: Option<LinkCaps> = None;
    for i in 0..count {
        let Some(off) = i.checked_mul(8).and_then(|o| o.checked_add(at)) else {
            return;
        };
        let Some(entry) = list.get_mut(off..off.saturating_add(8)) else {
            return;
        };
        if entry.len() < 8 {
            return;
        }
        let index = crate::le::idx::u32(entry, 0);
        let c = if bus_info_needs_link_caps(index) {
            *read.get_or_insert_with(&mut caps)
        } else {
            LinkCaps::default()
        };
        if let Some(v) = bus_info(index, c).or_else(|| bus_gart_info(index, family)) {
            put(entry, v);
        }
    }
}

/// Mask for `NV2080_CTRL_GPU_INFO_INDEX_INDEX` (bits `23:0`, `ctrl2080gpu.h:65`).
pub const GPU_INFO_INDEX_MASK: u32 = 0x00ff_ffff;

/// Extracts the 24-bit base index from a `GPU_GET_INFO_V2` entry's raw index word.
#[inline]
pub const fn gpu_info_base_index(raw: u32) -> u32 {
    raw & GPU_INFO_INDEX_MASK
}

/// As [`patch_bus_info_list`] for `NV2080_CTRL_CMD_GPU_GET_INFO_V2`.
pub fn patch_gpu_info_list(list: &mut [u8], at: usize, count: usize, family: Option<ArchFamily>) {
    for i in 0..count {
        let Some(off) = i.checked_mul(8).and_then(|o| o.checked_add(at)) else {
            return;
        };
        let Some(entry) = list.get_mut(off..off.saturating_add(8)) else {
            return;
        };
        if entry.len() < 8 {
            return;
        }
        let index = gpu_info_base_index(crate::le::idx::u32(entry, 0));
        if let Some(v) = gpu_info(index, family) {
            put(entry, v);
        }
    }
}

#[cfg(test)]
#[path = "cpu_rm_info_tests.rs"]
mod tests;
