//! Future transfer mechanics are not connected to public requests.
#![allow(dead_code)] // Only this unwired transfer POC has intentionally unused types.

use std::marker::PhantomData;

use anyhow::Result;
use vm_memory::Bytes;

use super::{
    AllExited, ExitFacts, Machine, MachineId, OperationEpoch, ResourceSet, Resources, state,
};
use crate::devices::{DeviceLocalHandles, DeviceStopReport};
use crate::memory::{AddressMap, Gpa, GpaLedger, GuestMemory, LocalMemoryHandles, MemoryLayout};

pub(crate) struct Handover;
pub(crate) struct Precopy;
pub(crate) struct Preparing;
pub(crate) struct Exporting;
pub(crate) struct FinalQuiesced;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionId(pub(crate) u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceMachineId(pub(crate) MachineId);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionKey {
    pub(crate) session: SessionId,
    pub(crate) source: SourceMachineId,
    pub(crate) epoch: OperationEpoch,
}

#[must_use]
pub(crate) struct ExportSession<M, P> {
    key: SessionKey,
    phase: PhantomData<(M, P)>,
}
impl<M, P> ExportSession<M, P> {
    fn final_quiesced(self) -> ExportSession<M, FinalQuiesced> {
        ExportSession {
            key: self.key,
            phase: PhantomData,
        }
    }
}

struct AssistOwner<M> {
    key: SessionKey,
    mode: PhantomData<M>,
}
impl<M> AssistOwner<M> {
    fn revoke(self) -> Result<(), (Self, anyhow::Error)> {
        unimplemented!("revoke and join transfer assists before returning the source owner")
    }
}
fn revoke_assist<M>(assist: &mut Option<AssistOwner<M>>) -> Result<()> {
    if let Some(owner) = assist.take()
        && let Err((owner, error)) = owner.revoke()
    {
        *assist = Some(owner);
        return Err(error);
    }
    Ok(())
}

// Proves conflicting domain admission is closed and accepted source work is drained.
#[must_use]
pub(crate) struct QuiescenceAdmission<M> {
    key: SessionKey,
    mode: PhantomData<M>,
}

pub(crate) struct LayoutFreeze<'a> {
    memory: &'a GuestMemory,
}
impl LayoutFreeze<'_> {
    pub(crate) fn records(&self) -> (&AddressMap, &GpaLedger, &MemoryLayout) {
        self.memory.record()
    }
    // A MemoryView would also grant writes and could outlive the layout freeze.
    pub(crate) fn read(&self, address: Gpa, bytes: &mut [u8]) -> Result<()> {
        self.memory.view().memory().read_slice(bytes, address)?;
        Ok(())
    }
}

#[must_use]
pub(crate) struct ExportSource<S, M, P> {
    machine: Machine<S>,
    session: ExportSession<M, P>,
    assist: Option<AssistOwner<M>>,
}
impl<S, M> ExportSource<S, M, Preparing> {
    fn new(machine: Machine<S>, session: SessionId, epoch: OperationEpoch) -> Self {
        let key = SessionKey {
            session,
            source: SourceMachineId(machine.resources.id),
            epoch,
        };
        Self {
            machine,
            session: ExportSession {
                key,
                phase: PhantomData,
            },
            assist: None,
        }
    }

    pub(crate) fn begin_export(
        self,
    ) -> Result<ExportSource<S, M, Exporting>, (Self, anyhow::Error)> {
        Err((self, unsupported()))
    }
}
impl<M> ExportSource<state::Running, M, Preparing> {
    pub(crate) fn running(
        machine: Machine<state::Running>,
        session: SessionId,
        epoch: OperationEpoch,
    ) -> Self {
        Self::new(machine, session, epoch)
    }
}
impl<M> ExportSource<state::Paused, M, Preparing> {
    pub(crate) fn paused(
        machine: Machine<state::Paused>,
        session: SessionId,
        epoch: OperationEpoch,
    ) -> Self {
        Self::new(machine, session, epoch)
    }
}
impl<S, M, P> ExportSource<S, M, P> {
    pub(crate) fn key(&self) -> SessionKey {
        self.session.key
    }
    pub(crate) fn establish_final_quiescence(&mut self) -> Result<QuiescenceAdmission<M>> {
        Err(anyhow::anyhow!(
            "Unsupported: transfer coordinator domain admission closure and source work draining are not implemented"
        ))
    }
    fn check_final_quiescence_admission(
        self,
        admission: QuiescenceAdmission<M>,
    ) -> Result<Self, (QuiescenceHeld<M>, anyhow::Error)> {
        if self.session.key != admission.key {
            return Err((
                QuiescenceHeld {
                    resources: self.machine.into_resources(),
                    key: self.session.key,
                    assist: self.assist,
                },
                anyhow::anyhow!("final quiescence admission session mismatch"),
            ));
        }
        Ok(self)
    }
    pub(crate) fn layout(&self) -> LayoutFreeze<'_> {
        LayoutFreeze {
            memory: &self.machine.resources.memory,
        }
    }
    pub(crate) fn abort(mut self) -> Result<Machine<S>, (Self, anyhow::Error)> {
        if let Err(error) = revoke_assist(&mut self.assist) {
            return Err((self, error));
        }
        Ok(self.machine)
    }
    pub(crate) fn request_stop(self) -> SourceShutdown<M> {
        SourceShutdown::new(self.machine.into_resources(), self.assist)
    }
}

#[must_use]
pub(crate) struct QuiescenceHeld<M> {
    resources: Resources,
    key: SessionKey,
    assist: Option<AssistOwner<M>>,
}
impl<M> QuiescenceHeld<M> {
    pub(crate) fn key(&self) -> SessionKey {
        self.key
    }
    pub(crate) fn layout(&self) -> LayoutFreeze<'_> {
        LayoutFreeze {
            memory: &self.resources.memory,
        }
    }
    pub(crate) fn request_stop(self) -> SourceShutdown<M> {
        SourceShutdown::new(self.resources, self.assist)
    }
}

#[must_use]
pub(crate) struct FinalExport<S, M> {
    machine: Machine<state::Paused>,
    session: ExportSession<M, FinalQuiesced>,
    assist: Option<AssistOwner<M>>,
    original: PhantomData<S>,
}
type RunningQuiescence<M> =
    Result<(FinalExport<state::Running, M>, Result<()>), (QuiescenceHeld<M>, anyhow::Error)>;

impl<M, P> ExportSource<state::Running, M, P> {
    pub(crate) fn final_quiesce(self, admission: QuiescenceAdmission<M>) -> RunningQuiescence<M> {
        let Self {
            machine,
            session,
            assist,
        } = self.check_final_quiescence_admission(admission)?;
        match machine.into_resources().quiesce(session.key.epoch) {
            Ok((machine, result)) => match FinalExport::new(machine, session, assist) {
                Ok(source) => Ok((source, result)),
                Err(held) => Err(held),
            },
            Err((resources, error)) => Err((
                QuiescenceHeld {
                    resources,
                    key: session.key,
                    assist,
                },
                error,
            )),
        }
    }
}
impl<M, P> ExportSource<state::Paused, M, P> {
    pub(crate) fn final_quiesce(
        self,
        admission: QuiescenceAdmission<M>,
    ) -> Result<FinalExport<state::Paused, M>, (QuiescenceHeld<M>, anyhow::Error)> {
        let source = self.check_final_quiescence_admission(admission)?;
        FinalExport::new(source.machine, source.session, source.assist)
    }
}
impl<S, M> FinalExport<S, M> {
    fn new<P>(
        machine: Machine<state::Paused>,
        session: ExportSession<M, P>,
        assist: Option<AssistOwner<M>>,
    ) -> Result<Self, (QuiescenceHeld<M>, anyhow::Error)> {
        if let Err(error) = machine.verify_quiescence() {
            return Err((
                QuiescenceHeld {
                    resources: machine.into_resources(),
                    key: session.key,
                    assist,
                },
                error,
            ));
        }
        Ok(Self {
            machine,
            session: session.final_quiesced(),
            assist,
            original: PhantomData,
        })
    }
    pub(crate) fn key(&self) -> SessionKey {
        self.session.key
    }
    pub(crate) fn layout(&self) -> LayoutFreeze<'_> {
        LayoutFreeze {
            memory: &self.machine.resources.memory,
        }
    }
    pub(crate) fn request_stop(self) -> SourceShutdown<M> {
        SourceShutdown::new(self.machine.into_resources(), self.assist)
    }
    pub(crate) fn commit(
        self,
        proof: CommitProof<M>,
    ) -> Result<LocalRelease, (Box<Self>, CommitProof<M>, anyhow::Error)> {
        if self.session.key != proof.key {
            return Err((
                Box::new(self),
                proof,
                anyhow::anyhow!("commit proof session mismatch"),
            ));
        }
        Ok(LocalRelease {
            local: retire_source(self, proof),
        })
    }
}
impl<M> FinalExport<state::Paused, M> {
    pub(crate) fn abort(mut self) -> Result<Machine<state::Paused>, (Self, anyhow::Error)> {
        if let Err(error) = revoke_assist(&mut self.assist) {
            return Err((self, error));
        }
        Ok(self.machine)
    }
}
#[must_use]
pub(crate) enum AbortRunningFailure<M> {
    Retained(FinalExport<state::Running, M>, anyhow::Error),
    Paused(Machine<state::Paused>, anyhow::Error),
}
impl<M> FinalExport<state::Running, M> {
    pub(crate) fn abort(mut self) -> Result<Machine<state::Running>, AbortRunningFailure<M>> {
        if let Err(error) = revoke_assist(&mut self.assist) {
            return Err(AbortRunningFailure::Retained(self, error));
        }
        self.machine
            .resume()
            .map_err(|(machine, error)| AbortRunningFailure::Paused(machine, error))
    }
}

#[must_use]
pub(crate) struct SourceShutdown<M> {
    resources: Resources,
    assist: Option<AssistOwner<M>>,
}
impl<M> SourceShutdown<M> {
    fn new(resources: Resources, assist: Option<AssistOwner<M>>) -> Self {
        resources.stop_handle().request_stop();
        Self { resources, assist }
    }
    pub(crate) fn reclaim(
        mut self,
        epoch: OperationEpoch,
    ) -> Result<(ExitFacts, Option<AllExited>), (Self, anyhow::Error)> {
        if let Err(error) = revoke_assist(&mut self.assist) {
            return Err((self, error));
        }
        Ok(self.resources.reclaim(epoch))
    }
}

#[must_use]
pub(crate) struct CommitProof<M> {
    key: SessionKey,
    mode: PhantomData<M>,
}
impl<S> FinalExport<S, Handover> {
    pub(crate) fn establish_commit(&mut self) -> Result<CommitProof<Handover>> {
        Err(anyhow::anyhow!(
            "Unsupported: same-host KVM mapping rebind and cleanup-right handover are not implemented"
        ))
    }
}
impl<S> FinalExport<S, Precopy> {
    pub(crate) fn establish_commit(&mut self) -> Result<CommitProof<Precopy>> {
        Err(anyhow::anyhow!(
            "Unsupported: remote final-copy transport and execution-right commit are not implemented"
        ))
    }
}

struct ReboundResources {
    devices: DeviceLocalHandles,
    vm_fd: kvm_ioctls::VmFd,
    memory: LocalMemoryHandles,
}
fn retire_source<S, M>(source: FinalExport<S, M>, proof: CommitProof<M>) -> ReboundResources {
    let _ = (&source, &proof);
    // Splitting and dropping registration/cleanup owners would revoke the target's rights.
    unimplemented!(
        "join local vCPUs, rebind mappings and transfer every cleanup right before returning local handles"
    )
}
#[must_use]
pub(crate) struct LocalRelease {
    local: ReboundResources,
}
impl LocalRelease {
    pub(crate) fn close(self) -> DeviceStopReport {
        let ReboundResources {
            devices,
            vm_fd,
            memory,
        } = self.local;
        let report = devices.close();
        drop(vm_fd);
        drop(memory);
        report
    }
}

pub(crate) struct Receiving;
pub(crate) struct Staged {
    resources: Box<ResourceSet>,
}
#[must_use]
pub(crate) struct Incoming<M, P> {
    key: SessionKey,
    target: MachineId,
    state: P,
    mode: PhantomData<M>,
}
impl<M> Incoming<M, Receiving> {
    pub(crate) fn new(key: SessionKey, target: MachineId) -> Self {
        Self {
            key,
            target,
            state: Receiving,
            mode: PhantomData,
        }
    }
    pub(crate) fn stage(self) -> Result<Incoming<M, Staged>, (Self, anyhow::Error)> {
        Err((self, unsupported()))
    }
}
impl<M> Incoming<M, Staged> {
    pub(crate) fn commit(
        self,
        proof: TakeoverProof<M>,
    ) -> Result<Machine<state::Paused>, (Self, TakeoverProof<M>, anyhow::Error)> {
        if self.key != proof.key || self.target != proof.target {
            return Err((
                self,
                proof,
                anyhow::anyhow!("takeover proof session or target mismatch"),
            ));
        }
        activate_incoming(self, proof)
    }
}
#[must_use]
pub(crate) struct TakeoverProof<M> {
    key: SessionKey,
    target: MachineId,
    mode: PhantomData<M>,
}
impl Incoming<Handover, Staged> {
    pub(crate) fn establish_takeover(&mut self) -> Result<TakeoverProof<Handover>> {
        Err(anyhow::anyhow!(
            "Unsupported: same-host KVM resource rebind and source execution-right retirement are not implemented"
        ))
    }
}
impl Incoming<Precopy, Staged> {
    pub(crate) fn establish_takeover(&mut self) -> Result<TakeoverProof<Precopy>> {
        Err(anyhow::anyhow!(
            "Unsupported: remote fresh-KVM staging and source execution-right retirement are not implemented"
        ))
    }
}
type TakeoverResult<M> =
    Result<Machine<state::Paused>, (Incoming<M, Staged>, TakeoverProof<M>, anyhow::Error)>;

fn activate_incoming<M>(
    incoming: Incoming<M, Staged>,
    proof: TakeoverProof<M>,
) -> TakeoverResult<M> {
    let _ = (&incoming, &proof);
    unimplemented!(
        "establish target ownership and quiescence using real takeover, not a fresh permit"
    )
}
fn unsupported() -> anyhow::Error {
    anyhow::anyhow!("Unsupported: transfer transport and assist mechanisms are not implemented")
}
