//! What the VMM is busy with while its state says so, and the request to answer after that.
//!
//! The decision layer knows that there is a job, but not what it works on. The shell keeps that
//! here, and hands the request back once the job has ended. There is only ever one, because no
//! other can start in a state that has one.

use std::future;
use std::path::PathBuf;

use api::snapshot::RestoreVm;
use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken};

use crate::snapshot::{self, LoadError, Loaded, SaveError, Snapshot};
use crate::task::Task;

pub(crate) struct Job {
    pub reply: ReplyToken<ApiResult<()>>,
    pub work: Work,
}

pub(crate) enum Work {
    /// The vCPUs report their state, to be saved to this directory.
    Capture(PathBuf),
    Save(Task<Result<(), SaveError>>),
    Load(Task<Result<Box<Loaded>, LoadError>>),
}

/// What came of a [`Job`].
pub(crate) enum Outcome {
    Saved(Result<(), SaveError>),
    Loaded(Result<Box<Loaded>, LoadError>),
}

impl Work {
    /// Starts to write `snapshot` to `dir`, if there is one.
    pub(crate) fn save(dir: PathBuf, snapshot: Result<Snapshot, SaveError>) -> Self {
        let task = snapshot.and_then(|snapshot| {
            Task::spawn(&threads::SNAPSHOT, move |cancel| {
                snapshot::save(&dir, &snapshot, cancel)
            })
            .map_err(SaveError::io("spawn a thread"))
        });
        Self::Save(task.unwrap_or_else(|error| Task::ready(Err(error))))
    }

    /// Starts to read what `config` describes.
    pub(crate) fn load(config: RestoreVm) -> Self {
        let task = Task::spawn(&threads::SNAPSHOT, move |cancel| {
            snapshot::load(&config, cancel).map(Box::new)
        });
        let task = task.map_err(LoadError::io("spawn a thread"));
        Self::Load(task.unwrap_or_else(|error| Task::ready(Err(error))))
    }
}

impl Job {
    /// Tells whoever asked for the job that it was called off, and has its thread stop.
    pub(crate) fn abandon(self) {
        let message = "the VMM is shutting down";
        self.reply
            .send(Err(ApiError::new(ApiErrorKind::ShuttingDown, message)));
    }
}

/// Waits for the job to end, if there is one. Takes it, and returns its request with the outcome.
///
/// Cancel-safe: nothing is taken before the job has ended.
pub(crate) async fn ended(job: &mut Option<Job>) -> (ReplyToken<ApiResult<()>>, Outcome) {
    let outcome = match job.as_mut().map(|job| &mut job.work) {
        None | Some(Work::Capture(_)) => future::pending().await,
        Some(Work::Save(task)) => {
            let result = task.finished().await;
            Outcome::Saved(result.unwrap_or(Err(SaveError::Panicked)))
        }
        Some(Work::Load(task)) => {
            let result = task.finished().await;
            Outcome::Loaded(result.unwrap_or(Err(LoadError::Panicked)))
        }
    };
    let job = job.take().expect("only a job has an outcome");
    (job.reply, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(work: Work) -> (Option<Job>, oneshot::Receiver<ApiResult<()>>) {
        let (sender, answer) = oneshot::channel();
        let reply = sender.into();
        (Some(Job { reply, work }), answer)
    }

    #[tokio::test]
    async fn a_job_that_ended_is_gone_and_its_request_is_not_answered_yet() {
        let error = SaveError::ClocksRun;
        let (mut current, answer) = job(Work::save(PathBuf::new(), Err(error)));
        let (reply, outcome) = ended(&mut current).await;
        assert!(current.is_none());
        assert!(matches!(outcome, Outcome::Saved(Err(SaveError::ClocksRun))));
        assert!(answer.try_recv().is_err());
        reply.send(Ok(()));

        let config = RestoreVm {
            dir: "/nonexistent".into(),
            resume: false,
            disks: vec![],
            serial: None,
            virtio_consoles: vec![],
        };
        let (mut current, _answer) = job(Work::load(config));
        let (reply, outcome) = ended(&mut current).await;
        assert!(matches!(
            outcome,
            Outcome::Loaded(Err(LoadError::Missing(_)))
        ));
        reply.send(Ok(()));
    }

    #[test]
    fn whoever_asked_for_an_abandoned_job_hears_of_it() {
        let (current, answer) = job(Work::Capture("/snapshot".into()));
        current.unwrap().abandon();
        let error = answer.try_recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ApiErrorKind::ShuttingDown);
    }
}
