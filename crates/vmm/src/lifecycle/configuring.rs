//! No VM yet: configuration edits, and launching the machine they describe.

use std::time::Instant;

use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken};

use crate::lifecycle::facts::ExitFacts;
use crate::lifecycle::running::{Running, Spawned};
use crate::lifecycle::step::{Effect, Next, Step};
use crate::lifecycle::vmm::Vmm;
use crate::machine::MachineSpecDraft;

/// No VM yet; configuration edits are recorded in a draft.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Configuring {
    draft: MachineSpecDraft,
}

impl Configuring {
    #[cfg(test)]
    pub(crate) fn draft(&self) -> &MachineSpecDraft {
        &self.draft
    }

    /// Records an edit. The draft is checked only when the VM starts, so edits can arrive in any
    /// order.
    pub(crate) fn edit(
        mut self,
        reply: ReplyToken<ApiResult<()>>,
        apply: impl FnOnce(&mut MachineSpecDraft),
    ) -> Step {
        apply(&mut self.draft);
        Step::to(Vmm::Configuring(self)).then(Effect::Reply(reply, Ok(())))
    }

    /// Hands the draft to the shell to build.
    pub(crate) fn start(self, reply: ReplyToken<ApiResult<()>>) -> Step {
        Step::launch(Launch {
            draft: self.draft,
            reply,
        })
    }

    /// Ends the VMM at once, since there is no machine to stop.
    pub(crate) fn stop(self, facts: ExitFacts) -> Step {
        Step::exit(facts)
    }
}

/// A `StartVm` whose machine the shell is building.
///
/// This is not a state of the VMM: the build is synchronous, so no input can reach a launch, and
/// the only way on is [`Self::finish`]. Inputs that arrive meanwhile are delayed, not lost.
pub(crate) struct Launch {
    draft: MachineSpecDraft,
    reply: ReplyToken<ApiResult<()>>,
}

impl Launch {
    /// Returns the configuration to build.
    pub(crate) fn draft(&self) -> &MachineSpecDraft {
        &self.draft
    }

    /// Takes the result of the build and answers `StartVm`, which succeeds only if the VM runs.
    /// After a failed build the draft stays editable.
    pub(crate) fn finish(self, now: Instant, built: ApiResult<Spawned>) -> Step {
        let Self { draft, reply } = self;
        let (step, result) = match built {
            Err(error) => (
                Step::to(Vmm::Configuring(Configuring { draft })),
                Err(error),
            ),
            Ok(spawned) => {
                let step = Running::start(now, spawned);
                let stopped = match &step.next {
                    Next::Exit(facts) => Some(facts),
                    Next::Continue(Vmm::Stopping(state)) => Some(state.facts()),
                    Next::Continue(_) | Next::Launch(_) => None,
                };
                let result = match stopped {
                    Some(facts) => Err(ApiError::new(
                        ApiErrorKind::Internal,
                        format_args!("the VM stopped while starting: {facts:?}"),
                    )),
                    None => Ok(()),
                };
                (step, result)
            }
        };
        step.then(Effect::Reply(reply, result))
    }
}
