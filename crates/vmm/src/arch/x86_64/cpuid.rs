//! Per-vCPU x86-64 CPUID filtering, V1/V2 topology stamping, and KVM TSC leaf injection.

use kvm_bindings::{CpuId, kvm_cpuid_entry2};
use primitive::VcpuId;

const CPUID_LEAF_VERSION_INFO: u32 = 0x1;
const CPUID_LEAF_CACHE_PARAMS: u32 = 0x4;
const CPUID_LEAF_EXT_TOPOLOGY_V1: u32 = 0xb;
const CPUID_LEAF_EXT_TOPOLOGY_V2: u32 = 0x1f;
const CPUID_LEAF_KVM_BASE: u32 = 0x4000_0000;
const CPUID_LEAF_KVM_TSC_FREQ: u32 = 0x4000_0010;
const CPUID_LEAF_EXT_FEATURES: u32 = 0x8000_0001;
const CPUID_LEAF_AMD_EXT_APIC: u32 = 0x8000_001e;
const CPUID_LEAF_AMD_EXT_TOPOLOGY: u32 = 0x8000_0026;

const ECX_VMX_BIT: u32 = 1 << 5;
const ECX_X2APIC_BIT: u32 = 1 << 21;
const ECX_HYPERVISOR_BIT: u32 = 1 << 31;
const EDX_HTT_BIT: u32 = 1 << 28;
const EXT_ECX_SVM_BIT: u32 = 1 << 2;

const CACHE_TYPE_MASK: u32 = 0x1f;
const CACHE_SHARING_SHIFT: u32 = 14;
const CACHE_SHARING_MASK: u32 = 0xfff;
const CACHE_CORE_IDS_SHIFT: u32 = 26;
const CACHE_CORE_IDS_MASK: u32 = 0x3f;

const TOPO_LEVEL_TYPE_SMT: u32 = 1 << 8;
const TOPO_LEVEL_TYPE_CORE: u32 = 2 << 8;

/// KVM's in-kernel LAPIC bus timer runs at 1 GHz (`APIC_BUS_CYCLE_NS = 1`).
const KVM_LAPIC_FREQ_KHZ: u32 = 1_000_000;

/// Stamps per-vCPU APIC ID, flat single-socket topology (`1 thread/core`, `num_cpus cores`),
/// cache sharing bounds, and optional KVM TSC frequency leaf into KVM's supported CPUID table.
pub(crate) fn filter_cpuid(
    cpuid: CpuId,
    vcpu_id: VcpuId,
    num_cpus: u8,
    tsc_khz: Option<u32>,
) -> CpuId {
    let apic_id = vcpu_id.raw();
    let num_cpus_u32 = u32::from(num_cpus.max(1));
    let core_shift = if num_cpus_u32 <= 1 {
        0
    } else {
        u32::BITS - (num_cpus_u32 - 1).leading_zeros()
    };
    let max_ids_mask = (1u32 << core_shift) - 1;

    let mut entries = cpuid.as_slice().to_vec();
    let mut found_kvm_tsc_leaf = false;

    for entry in &mut entries {
        match entry.function {
            CPUID_LEAF_VERSION_INFO => {
                // EBX[31:24] = initial APIC ID, EBX[23:16] = max addressable logical processor IDs.
                entry.ebx &= 0x0000_ffff;
                entry.ebx |= (apic_id & 0xff) << 24;
                entry.ebx |= (num_cpus_u32 & 0xff) << 16;

                // Advertise running under a hypervisor; disable nested VMX and x2APIC until
                // x2APIC routing lands so xAPIC + MP-table delivery stays consistent across hosts.
                entry.ecx |= ECX_HYPERVISOR_BIT;
                entry.ecx &= !(ECX_X2APIC_BIT | ECX_VMX_BIT);

                if num_cpus_u32 > 1 {
                    entry.edx |= EDX_HTT_BIT;
                } else {
                    entry.edx &= !EDX_HTT_BIT;
                }
            }
            CPUID_LEAF_CACHE_PARAMS => {
                if (entry.eax & CACHE_TYPE_MASK) != 0 {
                    let max_sharing = max_ids_mask.min(CACHE_SHARING_MASK);
                    let cur_sharing = (entry.eax >> CACHE_SHARING_SHIFT) & CACHE_SHARING_MASK;
                    let clamped_sharing = cur_sharing.min(max_sharing);
                    let core_ids = max_ids_mask.min(CACHE_CORE_IDS_MASK);

                    entry.eax &= !(CACHE_SHARING_MASK << CACHE_SHARING_SHIFT);
                    entry.eax |= clamped_sharing << CACHE_SHARING_SHIFT;
                    entry.eax &= !(CACHE_CORE_IDS_MASK << CACHE_CORE_IDS_SHIFT);
                    entry.eax |= core_ids << CACHE_CORE_IDS_SHIFT;
                }
            }
            CPUID_LEAF_EXT_TOPOLOGY_V1
            | CPUID_LEAF_EXT_TOPOLOGY_V2
            | CPUID_LEAF_AMD_EXT_TOPOLOGY => match entry.index {
                0 => {
                    entry.eax = 0;
                    entry.ebx = 1;
                    entry.ecx = TOPO_LEVEL_TYPE_SMT;
                    entry.edx = apic_id;
                }
                1 => {
                    entry.eax = core_shift;
                    entry.ebx = num_cpus_u32;
                    entry.ecx = TOPO_LEVEL_TYPE_CORE | 1;
                    entry.edx = apic_id;
                }
                idx => {
                    entry.eax = 0;
                    entry.ebx = 0;
                    entry.ecx = idx & 0xff;
                    entry.edx = apic_id;
                }
            },
            CPUID_LEAF_EXT_FEATURES => {
                entry.ecx &= !EXT_ECX_SVM_BIT;
            }
            CPUID_LEAF_AMD_EXT_APIC => {
                entry.eax = apic_id;
            }
            CPUID_LEAF_KVM_BASE => {
                if tsc_khz.is_some_and(|k| k > 0) {
                    entry.eax = entry.eax.max(CPUID_LEAF_KVM_TSC_FREQ);
                }
            }
            CPUID_LEAF_KVM_TSC_FREQ => {
                if let Some(khz) = tsc_khz.filter(|&k| k > 0) {
                    entry.eax = khz;
                    entry.ebx = KVM_LAPIC_FREQ_KHZ;
                    entry.ecx = 0;
                    entry.edx = 0;
                    found_kvm_tsc_leaf = true;
                }
            }
            _ => {}
        }
    }

    if let Some(khz) = tsc_khz.filter(|&k| k > 0)
        && !found_kvm_tsc_leaf
    {
        entries.push(kvm_cpuid_entry2 {
            function: CPUID_LEAF_KVM_TSC_FREQ,
            eax: khz,
            ebx: KVM_LAPIC_FREQ_KHZ,
            ..Default::default()
        });
    }

    CpuId::from_entries(&entries).expect("filtered CPUID entries fit within KVM_MAX_CPUID_ENTRIES")
}

#[cfg(test)]
mod tests {
    use kvm_bindings::{CpuId, kvm_cpuid_entry2};
    use primitive::VcpuId;

    use super::{
        CPUID_LEAF_CACHE_PARAMS, CPUID_LEAF_EXT_FEATURES, CPUID_LEAF_EXT_TOPOLOGY_V1,
        CPUID_LEAF_EXT_TOPOLOGY_V2, CPUID_LEAF_KVM_BASE, CPUID_LEAF_KVM_TSC_FREQ,
        CPUID_LEAF_VERSION_INFO, ECX_HYPERVISOR_BIT, ECX_VMX_BIT, ECX_X2APIC_BIT, EDX_HTT_BIT,
        EXT_ECX_SVM_BIT, KVM_LAPIC_FREQ_KHZ, filter_cpuid,
    };

    #[test]
    fn stamps_v1_v2_topology_cache_and_kvm_tsc_leaf() {
        let input = CpuId::from_entries(&[
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_VERSION_INFO,
                ebx: 0x00c0_0000,
                ecx: ECX_X2APIC_BIT | ECX_VMX_BIT,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_CACHE_PARAMS,
                index: 0,
                eax: (0x3f << 26) | (0xff << 14) | 1,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_TOPOLOGY_V1,
                index: 0,
                eax: 1,
                ebx: 2,
                ecx: 0x100,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_TOPOLOGY_V1,
                index: 1,
                eax: 8,
                ebx: 192,
                ecx: 0x201,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_TOPOLOGY_V2,
                index: 0,
                eax: 1,
                ebx: 2,
                ecx: 0x100,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_TOPOLOGY_V2,
                index: 1,
                eax: 8,
                ebx: 192,
                ecx: 0x201,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_TOPOLOGY_V2,
                index: 2,
                eax: 9,
                ebx: 192,
                ecx: 0x502,
                edx: 0,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_KVM_BASE,
                eax: 0x4000_0001,
                ..Default::default()
            },
            kvm_cpuid_entry2 {
                function: CPUID_LEAF_EXT_FEATURES,
                ecx: EXT_ECX_SVM_BIT,
                ..Default::default()
            },
        ])
        .unwrap();

        let out = filter_cpuid(input, VcpuId::new(3), 4, Some(3_200_000));
        let find = |func, idx| {
            out.as_slice()
                .iter()
                .find(|e| e.function == func && e.index == idx)
                .copied()
                .unwrap()
        };

        let leaf1 = find(CPUID_LEAF_VERSION_INFO, 0);
        assert_eq!(leaf1.ebx >> 24, 3);
        assert_eq!((leaf1.ebx >> 16) & 0xff, 4);
        assert_ne!(leaf1.ecx & ECX_HYPERVISOR_BIT, 0);
        assert_eq!(leaf1.ecx & (ECX_X2APIC_BIT | ECX_VMX_BIT), 0);
        assert_ne!(leaf1.edx & EDX_HTT_BIT, 0);

        let leaf4 = find(CPUID_LEAF_CACHE_PARAMS, 0);
        assert_eq!((leaf4.eax >> 14) & 0xfff, 3);
        assert_eq!((leaf4.eax >> 26) & 0x3f, 3);

        for topo_leaf in [CPUID_LEAF_EXT_TOPOLOGY_V1, CPUID_LEAF_EXT_TOPOLOGY_V2] {
            let sub0 = find(topo_leaf, 0);
            assert_eq!((sub0.eax, sub0.ebx, sub0.ecx, sub0.edx), (0, 1, 0x100, 3));
            let sub1 = find(topo_leaf, 1);
            assert_eq!((sub1.eax, sub1.ebx, sub1.ecx, sub1.edx), (2, 4, 0x201, 3));
        }
        let sub2 = find(CPUID_LEAF_EXT_TOPOLOGY_V2, 2);
        assert_eq!((sub2.eax, sub2.ebx, sub2.ecx, sub2.edx), (0, 0, 2, 3));

        let kvm_base = find(CPUID_LEAF_KVM_BASE, 0);
        assert_eq!(kvm_base.eax, CPUID_LEAF_KVM_TSC_FREQ);
        let kvm_tsc = find(CPUID_LEAF_KVM_TSC_FREQ, 0);
        assert_eq!(kvm_tsc.eax, 3_200_000);
        assert_eq!(kvm_tsc.ebx, KVM_LAPIC_FREQ_KHZ);

        let ext1 = find(CPUID_LEAF_EXT_FEATURES, 0);
        assert_eq!(ext1.ecx & EXT_ECX_SVM_BIT, 0);
    }
}
