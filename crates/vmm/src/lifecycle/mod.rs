mod facts;
mod stopping;

pub type VmmExitStatus = anyhow::Result<()>;

pub use self::facts::HostSignal;
#[allow(unused_imports, reason = "wired into vmm_main in upcoming work")]
pub(crate) use self::facts::{
    Executor, ExitFacts, FaultFact, GuestExitEvent, HostStopTrigger, StopCause, derive_exit_code,
};
#[allow(unused_imports, reason = "wired into vmm_main in upcoming work")]
pub(crate) use self::stopping::{
    Action, AllExited, Event, Finished, Phase, Running, Step, Stopping, step,
};
