use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use api::{ApiError, ApiResult, RawVmmOp, Reply, VmmOp, VmmRequest};
use tokio::sync::mpsc;

use crate::lifecycle::{ConfigEdit, Input, Op, Replies, RequestId, Vmm};
use crate::{ProcessContext, VmmExitStatus};

/// The vmm thread's end of the request channel.
pub(crate) struct VmmServer {
    rx: mpsc::UnboundedReceiver<VmmRequest>,
    next_id: u64,
    replies: BTreeMap<RequestId, Reply<ApiResult<()>>>,
}

impl VmmServer {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<VmmRequest>) -> Self {
        Self {
            rx,
            next_id: 0,
            replies: BTreeMap::new(),
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<VmmRequest> {
        self.rx.recv().await
    }

    /// Reply channels remain shell-owned; pure decisions receive only an id.
    pub(crate) fn dispatch(
        &mut self,
        request: VmmRequest,
        machine: &Vmm,
        ctx: &ProcessContext,
    ) -> Option<Input> {
        let (op, reply) = match request {
            VmmOp::Build(_, reply) => (Op::Build, reply),
            VmmOp::Start(_, reply) => (Op::Start, reply),
            VmmOp::Pause(_, reply) => (Op::Pause, reply),
            VmmOp::Resume(_, reply) => (Op::Resume, reply),
            VmmOp::SaveSnapshot(config, reply) => (Op::SaveSnapshot(config.0), reply),
            VmmOp::RestoreSnapshot(config, reply) => (Op::RestoreSnapshot(config.0), reply),
            VmmOp::ShutdownVmm(_, reply) => (Op::ShutdownVmm, reply),
            VmmOp::SetLifecyclePolicy(policy, reply) => (Op::SetLifecyclePolicy(policy.0), reply),
            VmmOp::PressPowerButton(_, reply) => (Op::PressPowerButton, reply),
            VmmOp::PowerOffVm(_, reply) => (Op::PowerOffVm, reply),
            VmmOp::SetCpus(cpus, reply) => (Op::Configure(ConfigEdit::SetCpus(cpus.0)), reply),
            VmmOp::SetMemoryMib(memory, reply) => {
                (Op::Configure(ConfigEdit::SetMemoryMib(memory.0)), reply)
            }
            VmmOp::SetConsole(console, reply) => {
                (Op::Configure(ConfigEdit::SetConsole(console.0)), reply)
            }
            VmmOp::SetBoot(boot, reply) => (Op::Configure(ConfigEdit::SetBoot(boot.0)), reply),
            VmmOp::AddDisk(disk, reply) => (Op::Configure(ConfigEdit::AddDisk(disk.0)), reply),
            VmmOp::GetInstanceInfo(_, reply) => {
                reply.send(api::instance_info::InstanceInfo {
                    id: ctx.id.clone(),
                    version: ctx.version.clone(),
                    state: machine.phase().into(),
                    diagnostic: machine.diagnostic(),
                });
                return None;
            }
            VmmOp::UpdateLogger(config, reply) => {
                let update = ctx.update_logger;
                std::thread::spawn(move || {
                    reply.send(update(config.0).map_err(|error| ApiError::msg(error.to_string())))
                });
                return None;
            }
            VmmOp::HandoverState(_, reply) => {
                reply.send(Err(ApiError::msg("transfer mechanism is not implemented")));
                return None;
            }
        };
        // Exhaustion affects only this request, never guest correctness. Do not
        // reuse an id while an older deferred pause request can still exist.
        let Some(next) = self.next_id.checked_add(1) else {
            reply.send(Err(ApiError::msg("request identity space exhausted")));
            return None;
        };
        let id = RequestId(self.next_id);
        self.next_id = next;
        self.replies.insert(id, reply);
        Some(Input::Op(id, op))
    }

    pub(crate) fn complete(&mut self, replies: Replies) {
        for (id, result) in replies {
            if let Some(reply) = self.replies.remove(&id) {
                reply.send(result);
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        for (_, reply) in std::mem::take(&mut self.replies) {
            reply.send(Err(ApiError::msg(
                "VMM stopped before the request completed",
            )));
        }
        self.rx.close();
        while let Ok(request) = self.rx.try_recv() {
            // Dropping queued replies disconnects their waiters. It does not
            // cancel any operation that was already admitted.
            drop(request);
        }
    }
}

#[cfg(test)]
mod tests {
    use api::instance_info::GetInstanceInfo;
    use api::lifecycle::{Pause, RestoreSnapshot, SaveSnapshot, SnapshotConfig};
    use api::logger::{LoggerConfig, UpdateLogger};

    use super::*;
    use crate::lifecycle::{ConfigDraft, Phase, Runtime};

    fn context() -> Option<ProcessContext> {
        let kvm_ctx = match crate::KvmContext::from_dev_path("/dev/kvm") {
            Ok(ctx) => ctx,
            Err(error) => {
                eprintln!("dispatch test unavailable without KVM context: {error:#}");
                return None;
            }
        };
        Some(ProcessContext {
            id: "test".into(),
            version: "test-version".into(),
            kvm_ctx,
            update_logger: |_| Err(std::io::Error::other("logger unavailable").into()),
        })
    }

    #[test]
    fn dispatch_owns_replies_and_isolates_logger_and_client_disconnects() {
        let Some(ctx) = context() else { return };
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut server = VmmServer::new(rx);
        let mut runtime = Runtime::new(Arc::new(ctx));
        let ctx = context().unwrap();
        let machine = Vmm::Configuring(ConfigDraft::default());
        let (request, reply) = GetInstanceInfo.into_vmm_request();
        assert!(server.dispatch(request, &machine, &ctx).is_none());
        let info = reply.recv().unwrap();
        assert_eq!(info.id, "test");
        assert_eq!(info.state, api::instance_info::VmmState::Configuring);
        let (request, reply) = UpdateLogger(LoggerConfig::default()).into_vmm_request();
        assert!(server.dispatch(request, &machine, &ctx).is_none());
        assert_eq!(
            reply.recv().unwrap().unwrap_err().to_string(),
            "logger unavailable"
        );
        let (request, reply) = Pause.into_vmm_request();
        let input = server.dispatch(request, &machine, &ctx).unwrap();
        assert!(matches!(input, Input::Op(RequestId(0), Op::Pause)));
        let Input::Op(id, op) = input else {
            unreachable!()
        };
        runtime.operation(id, op);
        server.complete(runtime.take_replies());
        assert!(reply.recv().unwrap().is_err());
        assert_eq!(machine.phase(), Phase::Configuring);
        // Dropped waiters never turn completion into a guest failure.
        let (request, reply) = Pause.into_vmm_request();
        drop(reply);
        let input = server.dispatch(request, &machine, &ctx).unwrap();
        let Input::Op(id, op) = input else {
            unreachable!()
        };
        runtime.operation(id, op);
        server.complete(runtime.take_replies());
        assert_eq!(machine.phase(), Phase::Configuring);
        assert!(server.replies.is_empty());
        for request in [
            SaveSnapshot(SnapshotConfig {
                path: "/snapshot".into(),
            })
            .into_vmm_request()
            .0,
            RestoreSnapshot(SnapshotConfig {
                path: "/snapshot".into(),
            })
            .into_vmm_request()
            .0,
        ] {
            assert!(matches!(
                server.dispatch(request, &machine, &ctx),
                Some(Input::Op(_, _))
            ));
        }
        server.finish();
    }
}

/// Cloneable VMM request sender; clones share a single-use join handle and keep the request channel open.
#[derive(Clone)]
pub struct VmmClient {
    pub(crate) thread_handle: Arc<Mutex<Option<thread::JoinHandle<VmmExitStatus>>>>,
    pub(crate) tx: mpsc::UnboundedSender<VmmRequest>,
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
    /// Success says the request was queued and nothing more: whether the operation
    /// ran, and what it produced, is still only what its reply says. An error means
    /// the vmm is gone, so the request it took with it will never be answered.
    pub fn send(&self, request: VmmRequest) -> Result<()> {
        self.tx
            .send(request)
            .map_err(|_| anyhow!("vmm server is no longer running"))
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
}
