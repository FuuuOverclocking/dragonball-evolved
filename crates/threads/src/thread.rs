use std::fmt::Display;
use std::panic::{self, AssertUnwindSafe};
use std::sync::OnceLock;
use std::thread::{Builder, JoinHandle};
use std::{io, process};

use seccomp::{Error, Filter, Mode, Rules};

/// A kind of thread.
#[derive(Debug)]
pub struct Thread {
    name: &'static str,
    rules: fn() -> Rules,
    filter: OnceLock<Filter>,
}

impl Thread {
    pub(crate) const fn new(name: &'static str, rules: fn() -> Rules) -> Self {
        Self {
            name,
            rules,
            filter: OnceLock::new(),
        }
    }

    pub(crate) fn prepare(&self, mode: Mode) -> Result<(), Error> {
        let filter = Filter::new((self.rules)(), mode)?;
        self.filter.set(filter).expect("filters are prepared once");
        Ok(())
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Runs `f` on a new thread, which is confined before that.
    ///
    /// The process aborts if the thread cannot be confined, as it does when a thread breaks its
    /// rules.
    pub fn spawn<T: Send + 'static>(
        &'static self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<JoinHandle<T>> {
        self.spawn_as(self.name.to_owned(), f)
    }

    /// Like [`Self::spawn`], for one of several threads of this kind. `instance` tells them apart
    /// and becomes part of the name.
    pub fn spawn_instance<T: Send + 'static>(
        &'static self,
        instance: impl Display,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<JoinHandle<T>> {
        self.spawn_as(format!("{}-{instance}", self.name), f)
    }

    #[expect(clippy::disallowed_methods, reason = "the one place that may")]
    fn spawn_as<T: Send + 'static>(
        &'static self,
        name: String,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<JoinHandle<T>> {
        Builder::new().name(name).spawn(move || {
            // The panic hook tells why. `f` cannot, because it has not begun.
            let confine = AssertUnwindSafe(|| self.confine().expect("confine the thread"));
            if panic::catch_unwind(confine).is_err() {
                process::abort();
            }
            f()
        })
    }

    /// Confines the calling thread for good, and all threads it creates from now on.
    pub fn confine(&self) -> Result<(), Error> {
        self.filter.get().map_or(Ok(()), Filter::install)
    }
}
