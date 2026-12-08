//! KVM memory research testbed exercising real `/dev/kvm` behavior and reclamation barriers.
//!
//! Scenarios:
//! - S1 (`s1_static_layout`): static layout with unmapped GPA hole and out-of-order `memfd` offsets.
//! - S4 (`s4_replace_slot`): memslot backing replacement constraints and transient transition holes.
//! - S6 (`s6_discard`): `PUNCH_HOLE`, `MADV_REMOVE`, `MADV_DONTNEED`, and page-pinning interactions.

mod backing;
mod guest;
mod interp;
mod s1_static_layout;
mod s4_replace_slot;
mod s6_discard;
