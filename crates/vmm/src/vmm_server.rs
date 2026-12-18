use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use api::{ApiError, ApiErrorKind, RawVmmOp, VmmRequest};
use tokio::sync::{mpsc, watch};

use crate::VmmExit;
use crate::lifecycle::HostSignal;

/// Requests that may wait in the queue to `vmm-main`; a full queue rejects new requests instead of
/// blocking their senders.
pub(crate) const REQUEST_QUEUE_CAPACITY: usize = 64;

/// The vmm thread's end of the request queue.
pub(crate) struct VmmServer {
    pub(crate) requests: mpsc::Receiver<VmmRequest>,
}

/// Creates the request queue between `vmm-main` and its clients.
pub(crate) fn channels() -> (VmmServer, mpsc::Sender<VmmRequest>) {
    let (requests_tx, requests) = mpsc::channel(REQUEST_QUEUE_CAPACITY);
    (VmmServer { requests }, requests_tx)
}

/// Creates the channel that carries host termination signals to `vmm-main`.
///
/// The channel carries the set of signals received so far. The set only grows, so keeping just
/// its latest value loses no signal, and API requests can never fill the channel.
pub fn signal_channel() -> (SignalForwarder, HostSignals) {
    let (tx, rx) = watch::channel(BTreeSet::new());
    (SignalForwarder(tx), HostSignals(rx))
}

/// Forwards host termination signals to `vmm-main`.
pub struct SignalForwarder(watch::Sender<BTreeSet<HostSignal>>);

/// `vmm-main`'s end of [`signal_channel`].
pub struct HostSignals(pub(crate) watch::Receiver<BTreeSet<HostSignal>>);

impl SignalForwarder {
    pub fn forward(&self, signal: HostSignal) {
        self.0.send_if_modified(|signals| signals.insert(signal));
    }
}

/// A request that could not be queued to `vmm-main`; it was rejected with this error without
/// running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    #[error("vmm request queue is full")]
    Full,
    #[error("vmm server is no longer running")]
    Closed,
}

impl From<SendError> for ApiError {
    fn from(error: SendError) -> Self {
        let kind = match error {
            SendError::Full => ApiErrorKind::Overloaded,
            SendError::Closed => ApiErrorKind::ShuttingDown,
        };
        ApiError::new(kind, error)
    }
}

/// Cloneable VMM request sender; clones share a single-use join handle and keep the request channel open.
#[derive(Clone)]
pub struct VmmClient {
    pub(crate) thread_handle: Arc<Mutex<Option<thread::JoinHandle<VmmExit>>>>,
    pub(crate) tx: mpsc::Sender<VmmRequest>,
}

impl VmmClient {
    pub async fn join_vmm_thread_async(&self) -> Result<VmmExit> {
        let handle = self
            .thread_handle
            .lock()
            .map_err(|e| anyhow!("lock vmm thread handle: {e}"))?
            .take()
            .context("vmm thread handle was already taken")?;

        tokio::task::spawn_blocking(move || {
            handle.join().map_err(|_| anyhow!("vmm thread panicked"))
        })
        .await
        .context("join tokio blocking task")?
    }

    /// Hand a request that already carries its own reply channel to the vmm thread.
    ///
    /// Success says the request was queued and nothing more: whether the operation
    /// ran, and what it produced, is still only what its reply says. An error means
    /// the queue is full or the vmm is gone; the request never ran, and its reply carries
    /// the same error.
    pub fn send(&self, request: VmmRequest) -> Result<(), SendError> {
        let (request, error) = match self.tx.try_send(request) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(request)) => (request, SendError::Full),
            Err(mpsc::error::TrySendError::Closed(request)) => (request, SendError::Closed),
        };
        request.reject(error.into());
        Err(error)
    }

    pub fn send_cmd<Req: RawVmmOp>(&self, request: Req) -> Result<()> {
        let (op, _) = request.into_vmm_request();
        Ok(self.send(op)?)
    }

    /// Blocks for a typed reply; channel failures are outer errors, while operation results stay in `Resp`.
    pub fn call<Req, Resp>(&self, request: Req) -> Result<Resp>
    where
        Req: RawVmmOp<Response = Resp>,
    {
        let (op, rx) = request.into_vmm_request();
        self.send(op)?;
        rx.recv().context("receive vmm reply")
    }

    /// Like [`Self::call`], but limits reply waiting after enqueueing; timeout does not cancel the operation.
    pub fn call_timeout<Req, Resp>(&self, request: Req, timeout: Duration) -> Result<Resp>
    where
        Req: RawVmmOp<Response = Resp>,
    {
        let (op, rx) = request.into_vmm_request();
        self.send(op)?;
        rx.recv_timeout(timeout).context("receive vmm reply")
    }

    /// Like [`Self::call`] without blocking; dropping its future after enqueueing does not cancel the operation.
    pub async fn call_async<Req, Resp>(&self, request: Req) -> Result<Resp>
    where
        Req: RawVmmOp<Response = Resp>,
    {
        let (op, rx) = request.into_vmm_request();
        self.send(op)?;
        rx.await.context("receive vmm reply")
    }
}

#[cfg(test)]
mod tests {
    use api::lifecycle::BuildVm;

    use super::*;

    fn client(tx: mpsc::Sender<VmmRequest>) -> VmmClient {
        VmmClient {
            thread_handle: Arc::new(Mutex::new(None)),
            tx,
        }
    }

    #[test]
    fn full_and_closed_queues_reject_the_request() {
        let (server, tx) = channels();
        let client = client(tx);
        let mut queued = Vec::new();
        for _ in 0..REQUEST_QUEUE_CAPACITY {
            let (request, reply) = BuildVm.into_vmm_request();
            client.send(request).unwrap();
            queued.push(reply);
        }

        let (request, reply) = BuildVm.into_vmm_request();
        assert_eq!(client.send(request), Err(SendError::Full));
        let error = reply.recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ApiErrorKind::Overloaded);

        let VmmServer { mut requests, .. } = server;
        requests.close();
        while let Ok(request) = requests.try_recv() {
            request.reject(ApiError::new(ApiErrorKind::ShuttingDown, "test"));
        }
        let (request, reply) = BuildVm.into_vmm_request();
        assert_eq!(client.send(request), Err(SendError::Closed));
        let error = reply.recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ApiErrorKind::ShuttingDown);
        for reply in queued {
            let error = reply.recv().unwrap().unwrap_err();
            assert_eq!(error.kind(), ApiErrorKind::ShuttingDown);
        }
    }

    #[test]
    fn forwarded_signals_accumulate_into_a_set() {
        let (forwarder, mut signals) = signal_channel();
        forwarder.forward(HostSignal::Term);
        forwarder.forward(HostSignal::Int);
        forwarder.forward(HostSignal::Term);
        assert!(signals.0.has_changed().unwrap());
        assert_eq!(
            *signals.0.borrow_and_update(),
            BTreeSet::from([HostSignal::Int, HostSignal::Term])
        );
        forwarder.forward(HostSignal::Int);
        assert!(!signals.0.has_changed().unwrap());
    }
}
