//! Who holds what it takes to serve a virtio device, and what to do about it next.
//!
//! The [`Core`](virtio::Core) of a device is the permission to access guest memory for it, and the
//! backend is what it is made from. `vmm-main` lends the core to a worker, and asks for it back
//! when the driver resets the device or the VM pauses. [`next_move`] looks only at how things are
//! now, not at why a core was asked for, so pauses, resets and stops may overlap in any order.
//!
//! This is the part of `docs/specs/lifecycle/QuiesceAndStop.tla` that `vmm-main` plays for its
//! workers. C10 to C17 are properties checked there.
//!
//! # Invariants
//!
//! - **Asked for once:** a worker is asked for the core only while it is [`Holder::Lent`], and told
//!   to exit only while nothing else is on its way to it or back (C15, C17).
//! - **Nothing is lent to a VM that does not run** (C10), and `vmm-main` keeps no core that is of
//!   use to a VM that does (C14).

use crate::vcpu::RunTarget;

/// Who has the backend `B` of a device, or the core `C` made from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder<B, C> {
    /// `vmm-main` has the backend. The driver has not started the device since its last reset.
    Backend(B),
    /// `vmm-main` has the core.
    Core(C),
    /// The worker has the core.
    Lent,
    /// The worker was asked to return the core.
    Recalled,
    /// The worker was told to exit, and has the backend.
    Dismissed,
    /// The worker has exited, and the device is of no use anymore.
    Lost,
}

/// What the driver wants from the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Demand {
    /// Nothing yet, or nothing until it has reset the device after a failure.
    Nothing,
    Service,
    /// That the device lets go of guest memory.
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Move {
    /// Send the core to the worker: [`Holder::Core`] becomes [`Holder::Lent`].
    Lend,
    /// Ask the worker for the core: [`Holder::Lent`] becomes [`Holder::Recalled`].
    Recall,
    /// Take the backend out of the core: [`Holder::Core`] becomes [`Holder::Backend`].
    TakeApart,
    /// Tell the driver that the reset is complete, which leaves it wanting [`Demand::Nothing`].
    FinishReset,
    /// Tell the worker to exit, and send it the backend to flush if `vmm-main` has it: becomes
    /// [`Holder::Dismissed`].
    Dismiss,
}

impl<B, C> Holder<B, C> {
    /// Whether nobody but `vmm-main` can use the core, and so nobody accesses guest memory for the
    /// device.
    pub(crate) fn is_home(&self) -> bool {
        matches!(self, Self::Backend(_) | Self::Core(_) | Self::Lost)
    }
}

/// Returns what to do next, or `None` if there is nothing to do but wait.
pub(crate) fn next_move<B, C>(
    target: RunTarget,
    holder: &Holder<B, C>,
    demand: Demand,
) -> Option<Move> {
    match (holder, target, demand) {
        // What the driver wants does not matter anymore. A core that is on its way back has to
        // arrive first, or nobody would flush the backend.
        (
            Holder::Backend(_) | Holder::Core(_) | Holder::Lent,
            RunTarget::Exit,
            Demand::Nothing | Demand::Service | Demand::Reset,
        ) => Some(Move::Dismiss),

        (Holder::Backend(_) | Holder::Lost, _, Demand::Reset) => Some(Move::FinishReset),
        (Holder::Core(_), _, Demand::Reset) => Some(Move::TakeApart),
        (Holder::Lent, _, Demand::Reset) => Some(Move::Recall),

        (Holder::Core(_), RunTarget::Run(_), Demand::Service) => Some(Move::Lend),
        (Holder::Lent, RunTarget::Park(_), Demand::Nothing | Demand::Service) => Some(Move::Recall),

        (
            Holder::Backend(_) | Holder::Core(_) | Holder::Lent | Holder::Lost,
            _,
            Demand::Nothing | Demand::Service,
        )
        | (Holder::Recalled | Holder::Dismissed, _, _) => None,
    }
}
