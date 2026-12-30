//! Closed580 `hypervisorIsVgxHyper` is an immutable build-product fact, plus
//! unlocked SR-IOV / vGPU host runtime configuration for kernel-side hypervisor
//! orchestration (no GRID license throttling, no CSP/guest PCI ID allowlists).
//!
//! `_nv036619rm` tail-calls Linux `os_is_vgx_hyper`, whose NV_VGX_HYPER
//! conditional is the OR of three conftest product defines. Xen support,
//! CPUID, PCI VF status and runtime guest presence do not supply these facts.
use nv_rs_core::hypervisor::{
    SriovCapConfig, SriovModeConfig, UnlockedVirtualizationPolicy, VgpuVersionRange,
};

/// The build omitted the deterministic product configuration resolver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnresolvedBuildProduct;

/// Immutable, resolved build receipt; callers cannot manufacture a native role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildProduct {
    dom0: bool,
    kvm: bool,
    device_vm: bool,
}

impl BuildProduct {
    /// Resolve only compiler configuration emitted by the build-product tool.
    pub const fn current() -> Result<Self, UnresolvedBuildProduct> {
        if !cfg!(nv_rs_build_product_resolved) {
            return Err(UnresolvedBuildProduct);
        }
        Ok(Self {
            dom0: cfg!(nv_rs_vgx_dom0),
            kvm: cfg!(nv_rs_vgx_kvm),
            device_vm: cfg!(nv_rs_vgx_device_vm),
        })
    }

    /// Unlocked KVM vGPU host build-product receipt (allows SR-IOV/vGPU on any GPU).
    pub const fn unlocked_kvm_vgpu_host() -> Self {
        Self {
            dom0: false,
            kvm: true,
            device_vm: false,
        }
    }

    /// The actual `os_is_vgx_hyper` predicate, independent of GPU state.
    pub const fn is_vgx_hyper(self) -> bool {
        self.dom0 || self.kvm || self.device_vm
    }

    /// Resolved NV_DOM0_KERNEL_PRESENT, NV_VGPU_KVM_BUILD, NV_DEVICE_VM_BUILD.
    pub const fn roles(self) -> [bool; 3] {
        [self.dom0, self.kvm, self.device_vm]
    }
}

/// Kernel-side SR-IOV / vGPU host state attached to a physical GPU adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KernelSriovHostState {
    pub policy: UnlockedVirtualizationPolicy,
    pub mode: SriovModeConfig,
    pub sriov_cap: SriovCapConfig,
    pub rpc_versions: VgpuVersionRange,
}

impl KernelSriovHostState {
    pub const fn unlocked_default(total_vfs: u16, vf_bar1_bytes: u64, vf_bar2_bytes: u64) -> Self {
        Self {
            policy: UnlockedVirtualizationPolicy::UNLOCKED,
            mode: SriovModeConfig::unlocked_sriov_host(),
            sriov_cap: SriovCapConfig::new(0x100, total_vfs, vf_bar1_bytes, vf_bar2_bytes),
            rpc_versions: VgpuVersionRange::DEFAULT_580,
        }
    }
}

#[cfg(test)]
#[cfg(feature = "host")]
mod tests {
    use super::*;

    #[test]
    fn build_product_roles_vgx_predicate_and_current_cfg() {
        for dom0 in [false, true] {
            for kvm in [false, true] {
                for device_vm in [false, true] {
                    let product = BuildProduct {
                        dom0,
                        kvm,
                        device_vm,
                    };
                    assert_eq!(product.roles(), [dom0, kvm, device_vm]);
                    assert_eq!(product.is_vgx_hyper(), dom0 || kvm || device_vm);
                }
            }
        }

        let unlocked = BuildProduct::unlocked_kvm_vgpu_host();
        assert_eq!(unlocked.roles(), [false, true, false]);
        assert!(unlocked.is_vgx_hyper());

        if cfg!(nv_rs_build_product_resolved) {
            assert_eq!(
                BuildProduct::current(),
                Ok(BuildProduct {
                    dom0: cfg!(nv_rs_vgx_dom0),
                    kvm: cfg!(nv_rs_vgx_kvm),
                    device_vm: cfg!(nv_rs_vgx_device_vm),
                })
            );
        } else {
            assert_eq!(BuildProduct::current(), Err(UnresolvedBuildProduct));
        }
    }

    #[test]
    fn kernel_sriov_host_state_unlocked_default_sets_expected_fields() {
        let state = KernelSriovHostState::unlocked_default(16, 256 * 1024 * 1024, 32 * 1024 * 1024);
        assert_eq!(state.policy, UnlockedVirtualizationPolicy::UNLOCKED);
        assert_eq!(state.mode, SriovModeConfig::unlocked_sriov_host());
        assert_eq!(
            state.sriov_cap,
            SriovCapConfig::new(0x100, 16, 256 * 1024 * 1024, 32 * 1024 * 1024)
        );
        assert_eq!(state.rpc_versions, VgpuVersionRange::DEFAULT_580);
    }
}
