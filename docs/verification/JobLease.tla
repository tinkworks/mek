------------------------------ MODULE JobLease ------------------------------
(***************************************************************************)
(* mek-jobs: one job's row, claimed, rescued and finished by competing      *)
(* workers (crates/mek-jobs: the Store trait, MemStore and PgStore, and the *)
(* Runner). It models the protocol as it is; docs/verification.md says how *)
(* to run it and what each config checks.                                  *)
(*                                                                         *)
(* - fetch claims an available row: running, attempt + 1 (one atomic step: *)
(*   FOR UPDATE SKIP LOCKED in Postgres, a mutex in MemStore).             *)
(* - complete, fail and snooze update the row only WHERE id = $1 AND       *)
(*   state = 'running'. The Runner's put-back of a job cancelled at        *)
(*   shutdown is a zero snooze.                                            *)
(* - rescue makes a running row available again, or discards it on its     *)
(*   last attempt. Time is not modeled: there is no heartbeat, and a live  *)
(*   worker can be slower than rescue_after (a paused process, a slow      *)
(*   store call), so a rescue can come at any moment a row is running.     *)
(* - A worker can crash while it holds a job: it records nothing, and the  *)
(*   row stays running until a rescue.                                     *)
(*                                                                         *)
(* One job is enough: rows don't interact. The configs use three workers, *)
(* so two stale runs can coexist with the current one.                     *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS
    Workers,      \* worker ids
    MaxAttempts,  \* the row's max_attempts
    MaxClaims,    \* bounds the model (a StateConstraint), not the protocol
    Outcomes,     \* what handlers may return: a subset of {"complete", "fail", "snooze"}
    Fence         \* which held run an outcome must match to apply; "none" is the current store

ASSUME MaxAttempts \in Nat \ {0}
ASSUME MaxClaims \in Nat
ASSUME Outcomes \subseteq {"complete", "fail", "snooze"}
ASSUME Fence \in {"none", "attempt", "lease"}

Terminal == {"completed", "discarded"}

VARIABLES
    state,    \* the row's state
    attempt,  \* the row's attempt column
    lease,    \* ghost: claims so far, so the n-th claim is lease n (the store has no such column)
    held      \* held[w]: the run worker w is executing; lease 0 when it holds none

vars == <<state, attempt, lease, held>>

Idle == [lease |-> 0, attempt |-> 0]

TypeOK ==
    /\ state \in {"available", "running"} \cup Terminal
    /\ attempt \in 0..MaxAttempts
    /\ lease \in Nat
    /\ held \in [Workers -> [lease : Nat, attempt : 0..MaxAttempts]]

Init ==
    /\ state = "available"
    /\ attempt = 0
    /\ lease = 0
    /\ held = [w \in Workers |-> Idle]

Holding(w) == held[w].lease # 0

Claim(w) ==
    /\ ~Holding(w)
    /\ state = "available"
    /\ state' = "running"
    /\ attempt' = attempt + 1
    /\ lease' = lease + 1
    /\ held' = [held EXCEPT ![w] = [lease |-> lease + 1, attempt |-> attempt + 1]]

\* The store's guard on complete, fail and snooze. Fence = "none" is today's guard; the others
\* are candidate fixes: also match the attempt the worker was handed, or a token unique to each
\* claim.
Applies(w) ==
    /\ state = "running"
    /\ CASE Fence = "none" -> TRUE
         [] Fence = "attempt" -> held[w].attempt = attempt
         [] Fence = "lease" -> held[w].lease = lease

Done(w) == held' = [held EXCEPT ![w] = Idle]

Complete(w) ==
    /\ "complete" \in Outcomes
    /\ Holding(w)
    /\ Done(w)
    /\ state' = IF Applies(w) THEN "completed" ELSE state
    /\ UNCHANGED <<attempt, lease>>

\* Discards when the row's attempt (not the worker's) is the last one.
Fail(w) ==
    /\ "fail" \in Outcomes
    /\ Holding(w)
    /\ Done(w)
    /\ state' = IF Applies(w)
                  THEN IF attempt >= MaxAttempts THEN "discarded" ELSE "available"
                  ELSE state
    /\ UNCHANGED <<attempt, lease>>

\* Available again without consuming an attempt.
Snooze(w) ==
    /\ "snooze" \in Outcomes
    /\ Holding(w)
    /\ Done(w)
    /\ IF Applies(w)
         THEN state' = "available" /\ attempt' = attempt - 1
         ELSE UNCHANGED <<state, attempt>>
    /\ UNCHANGED lease

Crash(w) ==
    /\ Holding(w)
    /\ Done(w)
    /\ UNCHANGED <<state, attempt, lease>>

Rescue ==
    /\ state = "running"
    /\ state' = IF attempt >= MaxAttempts THEN "discarded" ELSE "available"
    /\ UNCHANGED <<attempt, lease, held>>

Finish(w) == Complete(w) \/ Fail(w) \/ Snooze(w) \/ Crash(w)

\* Nothing left to do. Spelled out so that the deadlock check still flags any other stuck state.
Quiet == state \in Terminal /\ \A w \in Workers : ~Holding(w)

Next ==
    \/ Rescue
    \/ \E w \in Workers : Claim(w) \/ Finish(w)
    \/ Quiet /\ UNCHANGED vars

Spec == Init /\ [][Next]_vars

\* For liveness: a worker that holds a job eventually finishes or crashes, an idle worker claims
\* an available job, and the rescuer runs.
LiveSpec ==
    /\ Spec
    /\ WF_vars(Rescue)
    /\ \A w \in Workers : WF_vars(Claim(w)) /\ WF_vars(Finish(w))

ClaimBound == lease <= MaxClaims

-----------------------------------------------------------------------------
(* Properties the current design has (JobLease.cfg, every PR that touches  *)
(* this directory).                                                        *)

\* A runnable row has an attempt left: fail and rescue discard on the last one.
AvailableHasAttemptsLeft == state = "available" => attempt < MaxAttempts

\* A running row was claimed: snooze never takes attempt below zero.
RunningWasClaimed == state = "running" => attempt >= 1

\* completed and discarded are final: every update checks state = 'running'.
TerminalIsFinal == [][(state \in Terminal) => state' = state]_vars

\* Every job finishes, if handlers don't snooze forever (JobLease.liveness.cfg, run by hand).
Finishes == <>(state \in Terminal)

-----------------------------------------------------------------------------
(* The known gap. An outcome is keyed by id and state only, so a worker    *)
(* whose run was rescued and claimed again decides the newer run: a stale  *)
(* complete ends it while it still runs, a stale fail discards it or makes *)
(* it available beside it, a stale snooze refunds its attempt. With        *)
(* Fence = "none" tlala finds the counterexample in a few steps; with a    *)
(* fence (JobLease.fenced.cfg) it holds.                                   *)
OnlyTheCurrentRunDecides ==
    [][\A w \in Workers :
          (Holding(w) /\ held[w].lease # lease /\ held'[w] = Idle)
              => UNCHANGED <<state, attempt>>]_vars
=============================================================================
