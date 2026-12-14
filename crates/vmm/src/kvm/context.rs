use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use kvm_bindings::{CpuId, KVM_API_VERSION, KVM_MAX_CPUID_ENTRIES};
use kvm_ioctls::Kvm;

use crate::kvm::capability::REQUIRED_CAPS;
use crate::kvm::error::{KvmError, KvmOp, kvm_op};

pub struct KvmContext {
    pub fd: Kvm,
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

        Ok(Self { fd })
    }

    /// Queries the host KVM supported CPUID table (`KVM_GET_SUPPORTED_CPUID`).
    pub(crate) fn supported_cpuid(&self) -> Result<CpuId, KvmError> {
        self.fd
            .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
            .map_err(kvm_op(KvmOp::GetSupportedCpuid))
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

    #[test]
    fn supported_cpuid_contains_leaf_1() {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let cpuid = ctx.supported_cpuid().unwrap();
        let entries = cpuid.as_slice();
        assert!(!entries.is_empty());
        assert!(entries.iter().any(|entry| entry.function == 1));
    }
}
