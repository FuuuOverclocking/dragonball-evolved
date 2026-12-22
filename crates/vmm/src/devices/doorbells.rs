//! Which doorbells KVM answers on its own, and how to change that.

use std::collections::BTreeMap;

use primitive::Gpa;

/// Steps from one set of doorbells to another.
///
/// Removing first keeps an address from having two doorbells, which KVM refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DoorbellPlan<D> {
    pub remove: Vec<(Gpa, D)>,
    pub add: Vec<(Gpa, D)>,
}

/// Plans how to get from `current` to exactly the doorbells in `wanted`.
pub(super) fn plan<D: Copy + PartialEq>(
    current: &BTreeMap<Gpa, D>,
    wanted: &BTreeMap<Gpa, D>,
) -> DoorbellPlan<D> {
    let missing_from = |other: &BTreeMap<Gpa, D>, doorbells: &BTreeMap<Gpa, D>| {
        doorbells
            .iter()
            .filter(|&(addr, doorbell)| other.get(addr) != Some(doorbell))
            .map(|(&addr, &doorbell)| (addr, doorbell))
            .collect()
    };
    DoorbellPlan {
        remove: missing_from(wanted, current),
        add: missing_from(current, wanted),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use primitive::Gpa;
    use proptest::prelude::*;

    use super::plan;

    fn any_doorbells() -> impl Strategy<Value = BTreeMap<Gpa, u8>> {
        prop::collection::btree_map((0..6_u64).prop_map(Gpa::new), 0..3_u8, 0..6)
    }

    proptest! {
        #[test]
        fn every_plan_leads_to_what_is_wanted_without_a_collision(
            current in any_doorbells(),
            wanted in any_doorbells(),
        ) {
            let plan = plan(&current, &wanted);
            let mut doorbells = current;
            for (addr, doorbell) in plan.remove {
                prop_assert_eq!(doorbells.remove(&addr), Some(doorbell));
            }
            for (addr, doorbell) in plan.add {
                prop_assert_eq!(doorbells.insert(addr, doorbell), None);
            }
            prop_assert_eq!(doorbells, wanted);
        }

        #[test]
        fn nothing_changes_if_nothing_has_to(doorbells in any_doorbells()) {
            let plan = plan(&doorbells, &doorbells);
            prop_assert!(plan.remove.is_empty() && plan.add.is_empty());
        }
    }
}
