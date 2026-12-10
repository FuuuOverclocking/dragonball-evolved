//! Unforgeable zero-sized proof tokens encoding lifecycle convergence preconditions.

/// Proof that every vCPU thread is parked with `complete_userspace_io == NULL`, host chardev RX
/// is quiesced, and `memory` has `pending_retires == 0`.
#[derive(Debug)]
pub(crate) struct AllParked {
    _private: (),
}

impl AllParked {
    pub(super) fn mint() -> Self {
        Self { _private: () }
    }
}

/// Proof that every vCPU thread (and any chardev helper thread) has exited and been joined, so
/// `KvmVm` may be dropped and `HostMemory` may safely execute `munmap`.
#[derive(Debug)]
pub(crate) struct AllExited {
    _private: (),
}

impl AllExited {
    pub(super) fn mint() -> Self {
        Self { _private: () }
    }
}
