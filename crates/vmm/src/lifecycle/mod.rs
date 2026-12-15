mod facts;

pub type VmmExitStatus = anyhow::Result<()>;

#[allow(unused_imports, reason = "wired into vmm_main in upcoming work")]
pub(crate) use self::facts::{
    Executor, ExitFacts, FaultFact, GuestExitEvent, HostSignal, HostStopTrigger, StopCause,
    derive_exit_code,
};
