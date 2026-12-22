//! Which MSIs KVM injects on its own, and how to change that.

use std::collections::{BTreeMap, BTreeSet};

use primitive::{Gsi, MsiMessage};

/// What KVM has been told so far.
///
/// A GSI is bound while signals on its eventfd make KVM send its message. Unbound, the eventfd
/// collects the signals, and KVM sends one message when it is bound again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MsiRoutes {
    /// Includes the last message of GSIs that are not bound, so that masking and unmasking a
    /// vector does not change the routing table, which is the slowest part.
    pub messages: BTreeMap<Gsi, MsiMessage>,
    pub bound: BTreeSet<Gsi>,
}

/// Steps from one state of KVM to another, to be taken in the order of the fields.
///
/// Unbinding first keeps KVM from sending a message that is meant for later, and binding last keeps
/// it from sending one that is out of date.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MsiPlan {
    pub unbind: Vec<Gsi>,
    /// The whole new table, if it changes.
    pub set_messages: Option<BTreeMap<Gsi, MsiMessage>>,
    pub bind: Vec<Gsi>,
}

impl MsiRoutes {
    /// Plans how to have KVM send exactly the messages in `wanted`.
    pub(super) fn plan(&self, wanted: &BTreeMap<Gsi, MsiMessage>) -> MsiPlan {
        let mut messages = self.messages.clone();
        messages.extend(wanted);
        MsiPlan {
            unbind: self
                .bound
                .iter()
                .filter(|gsi| !wanted.contains_key(gsi))
                .copied()
                .collect(),
            set_messages: (messages != self.messages).then_some(messages),
            bind: wanted
                .keys()
                .filter(|gsi| !self.bound.contains(gsi))
                .copied()
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use primitive::{Gsi, MsiMessage};
    use proptest::prelude::*;

    use super::{MsiPlan, MsiRoutes};

    /// Does to `routes` what executing `plan` does to KVM, checking the order on the way.
    fn execute(mut routes: MsiRoutes, plan: MsiPlan) -> MsiRoutes {
        for gsi in plan.unbind {
            assert!(routes.bound.remove(&gsi), "{gsi:?} was not bound");
        }
        if let Some(messages) = plan.set_messages {
            routes.messages = messages;
        }
        for gsi in plan.bind {
            assert!(routes.messages.contains_key(&gsi), "{gsi:?} has no message");
            assert!(routes.bound.insert(gsi), "{gsi:?} was bound already");
        }
        routes
    }

    /// The messages KVM sends.
    fn sent(routes: &MsiRoutes) -> BTreeMap<Gsi, MsiMessage> {
        let bound = routes.bound.iter();
        bound.map(|gsi| (*gsi, routes.messages[gsi])).collect()
    }

    fn any_wanted() -> impl Strategy<Value = BTreeMap<Gsi, MsiMessage>> {
        let message = (0..3_u64, 0..3_u32).prop_map(|(address, data)| MsiMessage { address, data });
        prop::collection::btree_map((24..30_u32).prop_map(Gsi::new), message, 0..6)
    }

    proptest! {
        #[test]
        fn every_plan_leads_to_what_is_wanted_whatever_came_before(
            history in prop::collection::vec(any_wanted(), 1..8),
        ) {
            let mut routes = MsiRoutes::default();
            for wanted in history {
                let plan = routes.plan(&wanted);
                routes = execute(routes, plan);
                prop_assert_eq!(&sent(&routes), &wanted);
                prop_assert_eq!(routes.plan(&wanted), MsiPlan::default());
            }
        }

        #[test]
        fn masking_and_unmasking_leaves_the_table_alone(wanted in any_wanted()) {
            let routes = MsiRoutes::default();
            let plan = routes.plan(&wanted);
            let routes = execute(routes, plan);

            let mask = routes.plan(&BTreeMap::new());
            prop_assert_eq!(&mask.set_messages, &None);
            let unmask = execute(routes, mask).plan(&wanted);
            prop_assert_eq!(unmask.set_messages, None);
        }
    }
}
