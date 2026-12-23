//! No VM yet: the state of a saved one is being read.
//!
//! This is the business of the shell, which also builds the machine from it, in one go. What is
//! here is only that nothing else can happen meanwhile, except for shutting down.

use std::time::Instant;

use api::{ApiResult, ReplyToken};

use crate::lifecycle::configuring::Configuring;
use crate::lifecycle::facts::ExitFacts;
use crate::lifecycle::running::Spawned;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::vmm::Vmm;

/// Waits for the machine that was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Importing {
    /// Whether the VM is to run once it is there.
    pub(super) resume: bool,
}

impl Importing {
    /// Takes the machine, or why there is none, and answers `RestoreVm`. After a failure, the VMM is
    /// as if nobody had asked.
    pub(crate) fn finish(
        self,
        now: Instant,
        reply: ReplyToken<ApiResult<()>>,
        built: ApiResult<Spawned>,
    ) -> Step {
        match built {
            Ok(spawned) => spawned.begin(now, self.resume, reply),
            Err(error) => {
                let vmm = Vmm::Configuring(Configuring::default());
                Step::to(vmm).then(Effect::Reply(reply, Err(error)))
            }
        }
    }

    /// Ends the VMM at once, since there is no machine to stop.
    pub(crate) fn stop(self, facts: ExitFacts) -> Step {
        Step::exit(facts).then(Effect::AbandonJob)
    }
}
