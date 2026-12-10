//! Client/server channels between control-plane callers (`src/`) and `vmm-main`, including a
//! dedicated priority shutdown lane and linear reply guards.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use api::{ApiError, ApiResult, RawVmmOp, Reply, VmmRequest};
use tokio::sync::mpsc;

use crate::VmmExitStatus;
#[cfg(test)]
use crate::chardev::ChardevEndpoint;
#[cfg(test)]
use crate::kvm::FrozenKvmState;
#[cfg(test)]
use crate::vcpu::VcpuTestHold;

/// Linear reply wrapper guaranteeing every `ApiResult<T>` request receives exactly one answer.
///
/// If dropped without calling [`Self::send`] (for example when `ShutdownVmm` preempts an in-flight
/// `Busy(Pausing)` transition), `Drop` replies deterministically with an interruption error.
pub(crate) struct ApiReplyGuard<T> {
    reply: Option<Reply<ApiResult<T>>>,
}

impl<T> ApiReplyGuard<T> {
    pub(crate) fn new(reply: Reply<ApiResult<T>>) -> Self {
        Self { reply: Some(reply) }
    }

    pub(crate) fn send(mut self, value: ApiResult<T>) {
        if let Some(reply) = self.reply.take() {
            reply.send(value);
        }
    }
}

impl<T> Drop for ApiReplyGuard<T> {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            reply.send(Err(ApiError::msg("operation interrupted by VMM shutdown")));
        }
    }
}

/// Internal lifecycle operations used by `crates/vmm` tests before `crates/api` exposes HTTP
/// routes for them.
#[cfg(test)]
pub(crate) enum InternalOp {
    Pause(ApiReplyGuard<()>),
    Resume(ApiReplyGuard<()>),
    InspectFrozenState(oneshot::Sender<Option<Box<FrozenKvmState>>>),
    ConfigureTestHarness {
        chardev: Option<ChardevEndpoint>,
        error_hold: Option<bool>,
        stopping_timeout: Option<Option<Duration>>,
        vcpu0_hold: Option<VcpuTestHold>,
        reply: oneshot::Sender<()>,
    },
    InspectHostBase(oneshot::Sender<Option<usize>>),
}

/// The `vmm-main` thread's receiving ends of the request and priority shutdown channels.
pub(crate) struct VmmServer {
    pub(crate) rx: mpsc::UnboundedReceiver<VmmRequest>,
    pub(crate) shutdown_rx: mpsc::UnboundedReceiver<Reply<ApiResult<()>>>,
    #[cfg(test)]
    pub(crate) internal_rx: mpsc::UnboundedReceiver<InternalOp>,
}

impl VmmServer {
    pub(crate) fn new(
        rx: mpsc::UnboundedReceiver<VmmRequest>,
        shutdown_rx: mpsc::UnboundedReceiver<Reply<ApiResult<()>>>,
        #[cfg(test)] internal_rx: mpsc::UnboundedReceiver<InternalOp>,
    ) -> Self {
        Self {
            rx,
            shutdown_rx,
            #[cfg(test)]
            internal_rx,
        }
    }
}

/// Cloneable VMM request sender; clones share a single-use join handle and keep channels open.
#[derive(Clone)]
pub struct VmmClient {
    pub(crate) thread_handle: Arc<Mutex<Option<thread::JoinHandle<VmmExitStatus>>>>,
    pub(crate) tx: mpsc::UnboundedSender<VmmRequest>,
    pub(crate) shutdown_tx: mpsc::UnboundedSender<Reply<ApiResult<()>>>,
    #[cfg(test)]
    pub(crate) internal_tx: mpsc::UnboundedSender<InternalOp>,
}

impl VmmClient {
    pub async fn join_vmm_thread_async(&self) -> Result<VmmExitStatus> {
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
    /// `ShutdownVmm` is routed onto a dedicated priority shutdown lane so it can never be starved
    /// behind queued regular requests.
    pub fn send(&self, request: VmmRequest) -> Result<()> {
        match request {
            api::VmmOp::ShutdownVmm(_, reply) => self
                .shutdown_tx
                .send(reply)
                .map_err(|_| anyhow!("vmm server is no longer running")),
            other => self
                .tx
                .send(other)
                .map_err(|_| anyhow!("vmm server is no longer running")),
        }
    }

    pub fn send_cmd<Req: RawVmmOp>(&self, request: Req) -> Result<()> {
        let (op, _) = request.into_vmm_request();
        self.send(op)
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

    #[cfg(test)]
    pub(crate) async fn pause_async(&self) -> Result<ApiResult<()>> {
        let (tx, rx) = oneshot::channel();
        self.internal_tx
            .send(InternalOp::Pause(ApiReplyGuard::new(tx.into())))
            .map_err(|_| anyhow!("vmm server is no longer running"))?;
        rx.await.context("receive pause reply")
    }

    #[cfg(test)]
    pub(crate) async fn resume_async(&self) -> Result<ApiResult<()>> {
        let (tx, rx) = oneshot::channel();
        self.internal_tx
            .send(InternalOp::Resume(ApiReplyGuard::new(tx.into())))
            .map_err(|_| anyhow!("vmm server is no longer running"))?;
        rx.await.context("receive resume reply")
    }

    #[cfg(test)]
    pub(crate) async fn inspect_frozen_state_async(&self) -> Result<Option<Box<FrozenKvmState>>> {
        let (tx, rx) = oneshot::channel();
        self.internal_tx
            .send(InternalOp::InspectFrozenState(tx))
            .map_err(|_| anyhow!("vmm server is no longer running"))?;
        rx.await.context("receive frozen state snapshot")
    }

    #[cfg(test)]
    pub(crate) async fn inspect_host_base_async(&self) -> Result<Option<usize>> {
        let (tx, rx) = oneshot::channel();
        self.internal_tx
            .send(InternalOp::InspectHostBase(tx))
            .map_err(|_| anyhow!("vmm server is no longer running"))?;
        rx.await.context("receive host reservation base")
    }

    #[cfg(test)]
    pub(crate) async fn configure_test_harness_async(
        &self,
        chardev: Option<ChardevEndpoint>,
        error_hold: Option<bool>,
        stopping_timeout: Option<Option<Duration>>,
        vcpu0_hold: Option<VcpuTestHold>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.internal_tx
            .send(InternalOp::ConfigureTestHarness {
                chardev,
                error_hold,
                stopping_timeout,
                vcpu0_hold,
                reply: tx,
            })
            .map_err(|_| anyhow!("vmm server is no longer running"))?;
        rx.await.context("receive test harness ack")
    }
}
