//! KVM memory research testbed exercising real `/dev/kvm` behavior and reclamation barriers.
//!
//! Scenarios:
//! - S1 (`s1_static_layout`): static layout with unmapped GPA hole and out-of-order `memfd` offsets.

mod backing;
mod guest;
mod interp;
mod s1_static_layout;
