//! KVM memory research testbed exercising real `/dev/kvm` behavior and reclamation barriers.
//!
//! Scenarios:
//! - S1 (`s1_static_layout`): static layout with unmapped GPA hole and out-of-order `memfd` offsets.
//! - S2 (`s2_hotplug`): runtime hot-add and `virtio-mem` plug/retire driven by `crates/memory`.
//! - S3 (`s3_reclaim`): discard barrier races, long-lived I/O leases, reader overhead, and watchdogs.
//! - S4 (`s4_replace_slot`): memslot backing replacement constraints and transient transition holes.
//! - S6 (`s6_discard`): `PUNCH_HOLE`, `MADV_REMOVE`, `MADV_DONTNEED`, and page-pinning interactions.
//! - S8 (`s8_slots`): `KVM_X86_QUIRK_SLOT_ZAP_ALL` refault cost and memslot update scaling.

mod backing;
mod guest;
mod interp;
mod qsbr;
mod s1_static_layout;
mod s2_hotplug;
mod s3_reclaim;
mod s4_replace_slot;
mod s6_discard;
mod s8_slots;
