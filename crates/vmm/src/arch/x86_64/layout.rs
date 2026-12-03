use primitive::Gpa;

/// 1-page identity map address required by KVM before creating vCPUs; must be below `KVM_TSS_START`.
pub(crate) const KVM_IDENTITY_MAP_START: Gpa = Gpa::new(0xfffb_c000);

/// 3-page Task State Segment address required by KVM on Intel VT-x for real-mode execution.
pub(crate) const KVM_TSS_START: Gpa = Gpa::new(0xfffb_d000);
