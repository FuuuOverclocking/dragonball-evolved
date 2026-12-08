---------------------------- MODULE Q5Retire ----------------------------
(* Retire protocol for guest memory blocks: publish a view without the block,  *)
(* revoke projections, wait for barriers, then discard (commit point).         *)
(* See docs/specs/q5/README.md for variable/action mappings and TLC results.   *)
EXTENDS Naturals

CONSTANTS Readers, Blocks, MaxVer, Variant, LongLived, AllowRollback, None

ASSUME Variant \in {"NoBarrier", "QSBR", "QSBRLease", "QSBRLeaseEarlyObs", "QSBRLeaseOrderedObs"}
ASSUME LongLived \in BOOLEAN /\ AllowRollback \in BOOLEAN
ASSUME None \notin Blocks

VARIABLES
  ver,      \* current published view version
  views,    \* views[v]: set of plugged blocks in view version v
  rs,       \* reader thread state: "offline" or "online"
  snap,     \* view version an online reader loaded at its last quiescent point
  checked,  \* block a reader validated and is about to access, or None
  lease,    \* block held by a long-lived operation (e.g. in-flight I/O), or None
  bs,       \* block state: "Published", "Retiring" or "Discarded"
  gpTarget, \* first view version that excludes the block being retired
  proj,     \* external projection (KVM/VFIO/vhost-user): "mapped" or "revoked"
  data,     \* block contents: "valid" or "zero"
  acked,    \* guest has been told the block is unplugged
  drainSeen \* shell has observed LeasesDrained(b) and issued the proof (split variants)

vars == <<ver, views, rs, snap, checked, lease, bs, gpTarget, proj, data, acked, drainSeen>>

TypeOK ==
  /\ ver \in 0..MaxVer
  /\ views \in [0..MaxVer -> SUBSET Blocks]
  /\ rs \in [Readers -> {"offline", "online"}]
  /\ snap \in [Readers -> 0..MaxVer]
  /\ checked \in [Readers -> Blocks \cup {None}]
  /\ lease \in [Readers -> Blocks \cup {None}]
  /\ bs \in [Blocks -> {"Published", "Retiring", "Discarded"}]
  /\ gpTarget \in [Blocks -> 0..MaxVer]
  /\ proj \in [Blocks -> {"mapped", "revoked"}]
  /\ data \in [Blocks -> {"valid", "zero"}]
  /\ acked \in [Blocks -> BOOLEAN]
  /\ drainSeen \in [Blocks -> BOOLEAN]

Init ==
  /\ ver = 0
  /\ views = [v \in 0..MaxVer |-> IF v = 0 THEN Blocks ELSE {}]
  /\ rs = [r \in Readers |-> "offline"]
  /\ snap = [r \in Readers |-> 0]
  /\ checked = [r \in Readers |-> None]
  /\ lease = [r \in Readers |-> None]
  /\ bs = [b \in Blocks |-> "Published"]
  /\ gpTarget = [b \in Blocks |-> 0]
  /\ proj = [b \in Blocks |-> "mapped"]
  /\ data = [b \in Blocks |-> "valid"]
  /\ acked = [b \in Blocks |-> FALSE]
  /\ drainSeen = [b \in Blocks |-> FALSE]

\* Atomically publish view version ver + 1 with plugged set S.
Publish(S) ==
  /\ ver < MaxVer
  /\ ver' = ver + 1
  /\ views' = [views EXCEPT ![ver + 1] = S]

(* ---------------- Readers: vCPU threads and device workers ---------------- *)

\* Coming online (e.g. returning from KVM_RUN) loads the latest view.
GoOnline(r) ==
  /\ rs[r] = "offline"
  /\ rs' = [rs EXCEPT ![r] = "online"]
  /\ snap' = [snap EXCEPT ![r] = ver]
  /\ UNCHANGED <<ver, views, checked, lease, bs, gpTarget, proj, data, acked, drainSeen>>

\* Going offline (entering KVM_RUN, blocking on epoll) needs no open critical section.
\* Leases may stay held while offline: in-flight async I/O completes later.
GoOffline(r) ==
  /\ rs[r] = "online"
  /\ checked[r] = None
  /\ rs' = [rs EXCEPT ![r] = "offline"]
  /\ UNCHANGED <<ver, views, snap, checked, lease, bs, gpTarget, proj, data, acked, drainSeen>>

\* Quiescent point between event loop iterations: reload the latest view.
Quiescent(r) ==
  /\ rs[r] = "online"
  /\ checked[r] = None
  /\ snap[r] # ver
  /\ snap' = [snap EXCEPT ![r] = ver]
  /\ UNCHANGED <<ver, views, rs, checked, lease, bs, gpTarget, proj, data, acked, drainSeen>>

\* Time-of-check: validate b against the reader's (possibly stale) view.
Check(r, b) ==
  /\ rs[r] = "online"
  /\ checked[r] = None
  /\ b \in views[snap[r]]
  /\ checked' = [checked EXCEPT ![r] = b]
  /\ UNCHANGED <<ver, views, rs, snap, lease, bs, gpTarget, proj, data, acked, drainSeen>>

\* Time-of-use: the access lands in host memory; closes the critical section.
Write(r) ==
  /\ checked[r] # None
  /\ checked' = [checked EXCEPT ![r] = None]
  /\ UNCHANGED <<ver, views, rs, snap, lease, bs, gpTarget, proj, data, acked, drainSeen>>

AcquireLease(r, b) ==
  /\ LongLived
  /\ rs[r] = "online"
  /\ checked[r] = None
  /\ lease[r] = None
  /\ b \in views[snap[r]]
  /\ lease' = [lease EXCEPT ![r] = b]
  /\ UNCHANGED <<ver, views, rs, snap, checked, bs, gpTarget, proj, data, acked, drainSeen>>

ReleaseLease(r) ==
  /\ lease[r] # None
  /\ lease' = [lease EXCEPT ![r] = None]
  /\ UNCHANGED <<ver, views, rs, snap, checked, bs, gpTarget, proj, data, acked, drainSeen>>

(* ---------------- Writer: the single-threaded control plane ---------------- *)

BeginRetire(b) ==
  /\ bs[b] = "Published"
  /\ Publish(views[ver] \ {b})
  /\ bs' = [bs EXCEPT ![b] = "Retiring"]
  /\ gpTarget' = [gpTarget EXCEPT ![b] = ver + 1]
  /\ drainSeen' = [drainSeen EXCEPT ![b] = FALSE]
  /\ UNCHANGED <<rs, snap, checked, lease, proj, data, acked>>

\* Synchronous revocation (memslot delete, VFIO UNMAP_DMA, vhost-user ack).
RevokeProj(b) ==
  /\ bs[b] = "Retiring"
  /\ proj[b] = "mapped"
  /\ proj' = [proj EXCEPT ![b] = "revoked"]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, bs, gpTarget, data, acked, drainSeen>>

GracePassed(b) == \A r \in Readers : rs[r] = "offline" \/ snap[r] >= gpTarget[b]

LeasesDrained(b) == \A r \in Readers : lease[r] # b

\* Shell samples the lease count and issues LeasesDrained (split variants only).
ObserveDrained(b) ==
  /\ Variant \in {"QSBRLeaseEarlyObs", "QSBRLeaseOrderedObs"}
  /\ bs[b] = "Retiring"
  /\ ~drainSeen[b]
  /\ LeasesDrained(b)
  /\ (Variant = "QSBRLeaseOrderedObs" => GracePassed(b))
  /\ drainSeen' = [drainSeen EXCEPT ![b] = TRUE]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, bs, gpTarget, proj, data, acked>>

Barrier(b) ==
  /\ proj[b] = "revoked"
  /\ CASE Variant = "NoBarrier" -> TRUE
       [] Variant = "QSBR" -> GracePassed(b)
       [] Variant = "QSBRLease" -> GracePassed(b) /\ LeasesDrained(b)
       [] Variant = "QSBRLeaseEarlyObs" -> GracePassed(b) /\ drainSeen[b]
       [] Variant = "QSBRLeaseOrderedObs" -> GracePassed(b) /\ drainSeen[b]

\* Commit point: punch hole (RAM) or munmap (device memory).
CommitDiscard(b) ==
  /\ bs[b] = "Retiring"
  /\ Barrier(b)
  /\ bs' = [bs EXCEPT ![b] = "Discarded"]
  /\ data' = [data EXCEPT ![b] = "zero"]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, gpTarget, proj, acked, drainSeen>>

ReplyGuest(b) ==
  /\ bs[b] = "Discarded"
  /\ ~acked[b]
  /\ acked' = [acked EXCEPT ![b] = TRUE]
  /\ UNCHANGED <<ver, views, rs, snap, checked, lease, bs, gpTarget, proj, data, drainSeen>>

\* Before the commit point the retirement can be undone (e.g. reply BUSY).
Rollback(b) ==
  /\ AllowRollback
  /\ bs[b] = "Retiring"
  /\ Publish(views[ver] \cup {b})
  /\ bs' = [bs EXCEPT ![b] = "Published"]
  /\ proj' = [proj EXCEPT ![b] = "mapped"]
  /\ drainSeen' = [drainSeen EXCEPT ![b] = FALSE]
  /\ UNCHANGED <<rs, snap, checked, lease, gpTarget, data, acked>>

Plug(b) ==
  /\ bs[b] = "Discarded"
  /\ acked[b]
  /\ Publish(views[ver] \cup {b})
  /\ bs' = [bs EXCEPT ![b] = "Published"]
  /\ proj' = [proj EXCEPT ![b] = "mapped"]
  /\ data' = [data EXCEPT ![b] = "valid"]
  /\ acked' = [acked EXCEPT ![b] = FALSE]
  /\ drainSeen' = [drainSeen EXCEPT ![b] = FALSE]
  /\ UNCHANGED <<rs, snap, checked, lease, gpTarget>>

Next ==
  \/ \E r \in Readers :
       \/ GoOnline(r) \/ GoOffline(r) \/ Quiescent(r) \/ Write(r) \/ ReleaseLease(r)
       \/ \E b \in Blocks : Check(r, b) \/ AcquireLease(r, b)
  \/ \E b \in Blocks :
       \/ BeginRetire(b) \/ RevokeProj(b) \/ ObserveDrained(b)
       \/ CommitDiscard(b) \/ ReplyGuest(b) \/ Rollback(b) \/ Plug(b)

Fairness ==
  /\ \A r \in Readers :
       /\ SF_vars(Quiescent(r)) /\ SF_vars(GoOffline(r))
       /\ WF_vars(Write(r)) /\ WF_vars(ReleaseLease(r))
  /\ \A b \in Blocks :
       /\ WF_vars(RevokeProj(b)) /\ WF_vars(ObserveDrained(b))
       /\ WF_vars(CommitDiscard(b)) /\ WF_vars(ReplyGuest(b))

Spec == Init /\ [][Next]_vars /\ Fairness

(* ---------------- Properties (names match memory-q5.md section 7) ---------------- *)

Reachable(b) ==
  \/ proj[b] = "mapped"
  \/ \E r \in Readers : checked[r] = b \/ lease[r] = b
  \/ \E r \in Readers : rs[r] = "online" /\ b \in views[snap[r]]

\* R1 (and I3 when discard means munmap): nothing can reach a discarded block.
R1_NoReachAfterCommit == \A b \in Blocks : bs[b] = "Discarded" => ~Reachable(b)

I4_AckOrder == \A b \in Blocks : acked[b] => (bs[b] = "Discarded" /\ ~Reachable(b))

I7_NoDiscardWhilePinned ==
  \A b \in Blocks : bs[b] = "Discarded" =>
    (proj[b] = "revoked" /\ \A r \in Readers : lease[r] # b)

\* R2: contents stay intact before the commit point; rollback restores the view.
R2_IntactBeforeCommit == \A b \in Blocks : bs[b] # "Discarded" => data[b] = "valid"

PublishedConsistent ==
  \A b \in Blocks : bs[b] = "Published" => (b \in views[ver] /\ proj[b] = "mapped")

\* R3: every retirement completes (checked with AllowRollback = FALSE).
R3_RetireCompletes == \A b \in Blocks : (bs[b] = "Retiring") ~> (bs[b] = "Discarded")
=============================================================================
