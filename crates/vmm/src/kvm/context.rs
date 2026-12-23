use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use kvm_bindings::KVM_API_VERSION;
#[cfg(target_arch = "x86_64")]
use kvm_bindings::{CpuId, KVM_CAP_VCPU_ATTRIBUTES, KVM_CAP_XSAVE2, KVM_MAX_CPUID_ENTRIES};
use kvm_ioctls::Kvm;

use crate::kvm::capability::REQUIRED_CAPS;
use crate::kvm::state;

pub struct KvmContext {
    pub fd: Kvm,
    #[cfg(target_arch = "x86_64")]
    supported_cpuid: CpuId,
    /// The MSRs that make up the state of a vCPU.
    #[cfg(target_arch = "x86_64")]
    pub(super) state_msrs: Arc<[u32]>,
}

impl KvmContext {
    pub fn from_dev_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let c_path =
            CString::new(path.as_os_str().as_bytes()).context("invalid KVM device path")?;
        let fd = Kvm::new_with_path(&c_path)
            .with_context(|| format!("open KVM device {}", path.display()))?;
        let api_version = fd.get_api_version();
        ensure!(
            api_version == KVM_API_VERSION as i32,
            "unsupported KVM API version {api_version}, expected {KVM_API_VERSION}"
        );

        let missing: Vec<_> = REQUIRED_CAPS
            .iter()
            .copied()
            .filter(|&cap| !fd.check_extension(cap))
            .collect();
        ensure!(
            missing.is_empty(),
            "missing required KVM capabilities: {missing:?}"
        );

        // `Cap` lacks these. The first one has the TSC offset of a vCPU, since Linux 5.16, and the
        // second one all of its extended state, since Linux 5.17.
        #[cfg(target_arch = "x86_64")]
        for (cap, name) in [
            (KVM_CAP_VCPU_ATTRIBUTES, "vCPU attributes"),
            (KVM_CAP_XSAVE2, "KVM_GET_XSAVE2"),
        ] {
            ensure!(
                fd.check_extension_raw(cap.into()) > 0,
                "missing required KVM capability: {name}"
            );
        }

        #[cfg(target_arch = "x86_64")]
        let supported_cpuid = fd
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .context("query KVM supported CPUID")?;
        #[cfg(target_arch = "x86_64")]
        let state_msrs = state::state_msrs(
            fd.get_msr_index_list()
                .context("query the MSRs KVM supports")?
                .as_slice(),
        );

        Ok(Self {
            fd,
            #[cfg(target_arch = "x86_64")]
            supported_cpuid,
            #[cfg(target_arch = "x86_64")]
            state_msrs,
        })
    }

    /// Returns the host KVM supported CPUID table queried once when the KVM device was opened.
    ///
    /// The table is host-wide and immutable for the lifetime of the KVM fd; callers clone it and
    /// patch per-vCPU fields before calling `KVM_SET_CPUID2`.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn supported_cpuid(&self) -> &CpuId {
        &self.supported_cpuid
    }
}

#[cfg(test)]
mod tests {
    use super::KvmContext;

    #[test]
    fn rejects_path_with_nul() {
        let error = KvmContext::from_dev_path("/dev/kvm\0").err().unwrap();
        assert_eq!(error.to_string(), "invalid KVM device path");
    }

    #[test]
    fn rejects_non_kvm_device() {
        let error = KvmContext::from_dev_path("/dev/null").err().unwrap();
        assert!(error.to_string().contains("unsupported KVM API version"));
    }

    #[test]
    fn opens_dev_kvm_with_required_capabilities() {
        KvmContext::from_dev_path("/dev/kvm").unwrap();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn supported_cpuid_contains_leaf_1() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let entries = ctx.supported_cpuid().as_slice();
        assert!(!entries.is_empty());
        assert!(entries.iter().any(|entry| entry.function == 1));
    }
}
