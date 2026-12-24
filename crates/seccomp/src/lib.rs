//! Confines threads to the system calls they need, so that whoever takes over one of them can do
//! little to the host.
//!
//! Every thread installs a [`Filter`] of its own before it does anything else. The threads it
//! creates later inherit that and can only add to it, so the rules of a thread have to include those
//! of the threads it creates.
//!
//! All threads share their memory, so whoever controls one of them can sooner or later act through
//! any other. What the VMM as a whole cannot do is what no thread may do. That the rules differ
//! from thread to thread is one more obstacle, not a boundary.
//!
//! This crate knows how to describe, compile and install rules. The threads and their rules are in
//! `threads`.

mod rules;

use std::env::consts::ARCH;

use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};

pub use crate::rules::{Arg, Rules};

/// What happens to a thread that breaks its rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// It gets a SIGSYS, whose default action ends the process.
    Enforce,
    /// The kernel logs the system call and carries it out.
    Log,
    /// There are no rules.
    Off,
}

/// Rules in the form the kernel takes, or none at all.
#[derive(Debug)]
pub struct Filter(Option<BpfProgram>);

#[derive(Debug, thiserror::Error)]
#[error("seccomp: {0}")]
pub struct Error(#[source] seccompiler::Error);

impl Filter {
    pub fn new(rules: Rules, mode: Mode) -> Result<Self, Error> {
        let otherwise = match mode {
            Mode::Enforce => SeccompAction::Trap,
            Mode::Log => SeccompAction::Log,
            Mode::Off => return Ok(Self(None)),
        };
        let compile = || -> Result<BpfProgram, seccompiler::BackendError> {
            let arch = ARCH.try_into()?;
            SeccompFilter::new(rules.compile()?, otherwise, SeccompAction::Allow, arch)?.try_into()
        };
        let program = compile().map_err(|error| Error(error.into()))?;
        Ok(Self(Some(program)))
    }

    /// Confines the calling thread, for good, and all threads it creates from now on.
    pub fn install(&self) -> Result<(), Error> {
        match &self.0 {
            Some(program) => seccompiler::apply_filter(program).map_err(Error),
            None => Ok(()),
        }
    }
}
