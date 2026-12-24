use std::fmt::Display;
use std::io;
use std::thread::{Builder, JoinHandle};

/// A kind of thread.
#[derive(Debug)]
pub struct Thread {
    name: &'static str,
}

impl Thread {
    pub(crate) const fn new(name: &'static str) -> Self {
        Self { name }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Runs `f` on a new thread.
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
        Builder::new().name(name).spawn(f)
    }
}
