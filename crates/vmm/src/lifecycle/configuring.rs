//! No VM yet: configuration edits, and building the machine they describe.

use std::time::Instant;

use api::snapshot::RestoreVm;
use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken};

use crate::lifecycle::facts::ExitFacts;
use crate::lifecycle::importing::Importing;
use crate::lifecycle::running::Spawned;
use crate::lifecycle::step::{Effect, Step};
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

    /// Records an edit. The draft is checked only when the VM is built, so edits can arrive in any
    /// order.
    pub(crate) fn edit(
        mut self,
        reply: ReplyToken<ApiResult<()>>,
        apply: impl FnOnce(&mut MachineSpecDraft),
    ) -> Step {
        apply(&mut self.draft);
        Step::to(Vmm::Configuring(self)).then(Effect::Reply(reply, Ok(())))
    }

    /// Hands the draft to the shell to build. The VM is then to run if `resume` says so, and paused
    /// otherwise.
    pub(crate) fn build(self, resume: bool, reply: ReplyToken<ApiResult<()>>) -> Step {
        Step::launch(Launch {
            draft: self.draft,
            resume,
            reply,
        })
    }

    /// Has the shell read a saved VM instead, if nothing has been configured.
    pub(crate) fn restore(self, config: RestoreVm, reply: ReplyToken<ApiResult<()>>) -> Step {
        if self != Self::default() {
            let error = ApiError::new(
                ApiErrorKind::InvalidState,
                "a VM that has been configured cannot be restored: the snapshot has all of that",
            );
            return Step::to(Vmm::Configuring(self)).then(Effect::Reply(reply, Err(error)));
        }
        let importing = Importing {
            resume: config.resume,
        };
        Step::to(Vmm::Importing(importing)).then(Effect::StartRestore(config, reply))
    }

    /// Ends the VMM at once, since there is no machine to stop.
    pub(crate) fn stop(self, facts: ExitFacts) -> Step {
        Step::exit(facts)
    }
}

/// A `BuildVm` or `StartVm` whose machine the shell is building.
///
/// This is not a state of the VMM: the build is synchronous, so no input can reach a launch, and
/// the only way on is [`Self::finish`]. Inputs that arrive meanwhile are delayed, not lost.
pub(crate) struct Launch {
    draft: MachineSpecDraft,
    resume: bool,
    reply: ReplyToken<ApiResult<()>>,
}

impl Launch {
    /// Returns the configuration to build.
    pub(crate) fn draft(&self) -> &MachineSpecDraft {
        &self.draft
    }

    /// Takes the result of the build and answers the request. After a failed build the draft stays
    /// editable.
    pub(crate) fn finish(self, now: Instant, built: ApiResult<Spawned>) -> Step {
        let Self {
            draft,
            resume,
            reply,
        } = self;
        match built {
            Ok(spawned) => spawned.begin(now, resume, reply),
            Err(error) => {
                let vmm = Vmm::Configuring(Configuring { draft });
                Step::to(vmm).then(Effect::Reply(reply, Err(error)))
            }
        }
    }
}
