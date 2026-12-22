-------------------------- MODULE TaskLifecycle --------------------------
(* Bounded model of tasks, workers that crash or go stale, one exclusive   *)
(* resource, effect intents and the external world. It covers what the     *)
(* pure kernel cannot see: interleaving, lost observations, real effects.  *)
(* Left to the kernel model: pause, deny, block without an effect, unknown *)
(* observations and findings, and pure/read effects (as "idempotent").     *)
(* Recovering a verifying task restarts it as running, a superset of the   *)
(* kernel's behaviour. Recovery assumes the per-task process lock.         *)
EXTENDS Naturals, FiniteSets, TLC
CONSTANTS Tasks, Keys, MaxAttempt, MaxEffect,
          BlindReplay,   \* TRUE seeds the bug "recovery re-runs any effect"
          NoFence        \* TRUE seeds the bug "stale workers may commit"
VARIABLES phase, attempt, effects, open, cancelling, passed,
          worker,   \* attempts whose worker process still exists
          pending,  \* worker holds an execution authorization (its attempt) or 0
          applied,  \* times the current effect really happened
          lease,    \* holder of the exclusive resource
          byKey,    \* submission key -> task
          finalBy   \* attempt whose worker finalized the task, or 0
vars == <<phase, attempt, effects, open, cancelling, passed, worker, pending, applied, lease, byKey, finalBy>>

None == "none"
Classes == {"idempotent", "reconcilable", "uncertain"}
Terminal == {"succeeded", "failed", "cancelled"}
Phases == {"absent", "queued", "running", "blocked", "recovering", "verifying"} \cup Terminal

Init ==
  /\ phase = [t \in Tasks |-> "absent"]
  /\ attempt = [t \in Tasks |-> 0]
  /\ effects = [t \in Tasks |-> 0]
  /\ open = [t \in Tasks |-> None]
  /\ cancelling = [t \in Tasks |-> FALSE]
  /\ passed = [t \in Tasks |-> FALSE]
  /\ worker = [t \in Tasks |-> {}]
  /\ pending = [t \in Tasks |-> 0]
  /\ applied = [t \in Tasks |-> 0]
  /\ lease = None
  /\ byKey = [k \in Keys |-> None]
  /\ finalBy = [t \in Tasks |-> 0]

\* A repeated key returns the existing task: only an unused key creates one.
Submit(t, k) ==
  /\ phase[t] = "absent" /\ byKey[k] = None
  /\ phase' = [phase EXCEPT ![t] = "queued"]
  /\ byKey' = [byKey EXCEPT ![k] = t]
  /\ UNCHANGED <<attempt, effects, open, cancelling, passed, worker, pending, applied, lease, finalBy>>

Spawn(t) == /\ attempt' = [attempt EXCEPT ![t] = @ + 1]
            /\ worker' = [worker EXCEPT ![t] = @ \cup {attempt[t] + 1}]

Start(t) ==
  /\ phase[t] = "queued" /\ lease = None /\ attempt[t] < MaxAttempt
  /\ phase' = [phase EXCEPT ![t] = "running"]
  /\ lease' = t
  /\ Spawn(t)
  /\ UNCHANGED <<effects, open, cancelling, passed, pending, applied, byKey, finalBy>>

May(t, w) == w \in worker[t] /\ (NoFence \/ w = attempt[t])

Propose(t, w, c) ==
  /\ May(t, w) /\ phase[t] = "running" /\ open[t] = None /\ effects[t] < MaxEffect
  /\ effects' = [effects EXCEPT ![t] = @ + 1]
  /\ open' = [open EXCEPT ![t] = c]
  /\ applied' = [applied EXCEPT ![t] = 0]
  /\ pending' = [pending EXCEPT ![t] = w]
  /\ UNCHANGED <<phase, attempt, cancelling, passed, worker, lease, byKey, finalBy>>

\* The side effect itself, outside any transaction.
Execute(t) ==
  /\ pending[t] # 0 /\ pending[t] \in worker[t]
  /\ applied' = [applied EXCEPT ![t] = @ + 1]
  /\ pending' = [pending EXCEPT ![t] = 0]
  /\ UNCHANGED <<phase, attempt, effects, open, cancelling, passed, worker, lease, byKey, finalBy>>

Observe(t, w) ==
  /\ May(t, w) /\ phase[t] = "running" /\ open[t] # None /\ pending[t] = 0 /\ applied[t] > 0
  /\ open' = [open EXCEPT ![t] = None]
  /\ UNCHANGED <<phase, attempt, effects, cancelling, passed, worker, pending, applied, lease, byKey, finalBy>>

Verify(t, w) ==
  /\ May(t, w) /\ phase[t] = "running" /\ open[t] = None
  /\ phase' = [phase EXCEPT ![t] = "verifying"]
  /\ \E ok \in BOOLEAN : passed' = [passed EXCEPT ![t] = ok]
  /\ UNCHANGED <<attempt, effects, open, cancelling, worker, pending, applied, lease, byKey, finalBy>>

Finish(t, p) == /\ phase' = [phase EXCEPT ![t] = p]
                /\ lease' = IF lease = t THEN None ELSE lease

Accept(t, w) ==
  /\ May(t, w) /\ phase[t] = "verifying" /\ passed[t] /\ Finish(t, "succeeded")
  /\ finalBy' = [finalBy EXCEPT ![t] = w]
  /\ UNCHANGED <<attempt, effects, open, cancelling, passed, worker, pending, applied, byKey>>

Fail(t, w) ==
  /\ May(t, w) /\ phase[t] \in {"running", "verifying"} /\ open[t] = None
  /\ Finish(t, "failed")
  /\ finalBy' = [finalBy EXCEPT ![t] = w]
  /\ UNCHANGED <<attempt, effects, open, cancelling, passed, worker, pending, applied, byKey>>

\* Process death. An authorization not yet used dies with its worker.
Crash(t, w) ==
  /\ w \in worker[t]
  /\ worker' = [worker EXCEPT ![t] = @ \ {w}]
  /\ pending' = [pending EXCEPT ![t] = IF @ = w THEN 0 ELSE @]
  /\ UNCHANGED <<phase, attempt, effects, open, cancelling, passed, applied, lease, byKey, finalBy>>

\* The per-task process lock: recovery waits until no worker holds an
\* authorization. A stale worker may still exist and try to commit.
Recover(t) ==
  /\ phase[t] \in {"running", "verifying", "recovering"}
  /\ pending[t] = 0 /\ attempt[t] < MaxAttempt
  /\ Spawn(t)
  /\ passed' = [passed EXCEPT ![t] = FALSE]
  /\ LET rerun == BlindReplay \/ open[t] = "idempotent" IN
     CASE open[t] = None ->
            /\ phase' = [phase EXCEPT ![t] = "running"]
            /\ UNCHANGED <<open, pending, applied, lease>>
       [] open[t] # None /\ rerun /\ cancelling[t] ->
            /\ Finish(t, "cancelled")
            /\ open' = [open EXCEPT ![t] = None]
            /\ UNCHANGED <<pending, applied>>
       [] open[t] # None /\ rerun /\ ~cancelling[t] ->
            /\ phase' = [phase EXCEPT ![t] = "running"]
            /\ pending' = [pending EXCEPT ![t] = attempt[t] + 1]
            /\ UNCHANGED <<open, applied, lease>>
       [] open[t] = "reconcilable" /\ ~rerun ->
            /\ phase' = [phase EXCEPT ![t] = "recovering"]
            /\ UNCHANGED <<open, pending, applied, lease>>
       [] OTHER ->
            /\ phase' = [phase EXCEPT ![t] = "blocked"]
            /\ UNCHANGED <<open, pending, applied, lease>>
  /\ UNCHANGED <<effects, cancelling, byKey, finalBy>>

\* `happened` is read from the real world (or stated by the owner).
Settle(t, w) ==
  LET happened == applied[t] > 0 IN
  /\ IF cancelling[t]
       THEN /\ Finish(t, "cancelled") /\ open' = [open EXCEPT ![t] = None] /\ UNCHANGED pending
       ELSE /\ phase' = [phase EXCEPT ![t] = "running"]
            /\ UNCHANGED lease
            /\ IF happened
                 THEN open' = [open EXCEPT ![t] = None] /\ UNCHANGED pending
                 ELSE pending' = [pending EXCEPT ![t] = w] /\ UNCHANGED open

Reconcile(t, w) ==
  /\ May(t, w) /\ phase[t] = "recovering" /\ open[t] = "reconcilable" /\ pending[t] = 0
  /\ Settle(t, w)
  /\ UNCHANGED <<attempt, effects, cancelling, passed, worker, applied, byKey, finalBy>>

Resolve(t) ==
  /\ phase[t] = "blocked" /\ open[t] # None /\ attempt[t] < MaxAttempt
  /\ Spawn(t) /\ Settle(t, attempt[t] + 1)
  /\ UNCHANGED <<effects, cancelling, passed, applied, byKey, finalBy>>

Cancel(t) ==
  /\ phase[t] \notin Terminal \cup {"absent"} /\ ~cancelling[t]
  /\ cancelling' = [cancelling EXCEPT ![t] = TRUE]
  /\ CASE open[t] = None -> Finish(t, "cancelled") /\ UNCHANGED attempt
       [] open[t] # None /\ phase[t] = "blocked" -> UNCHANGED <<phase, lease, attempt>>
       [] OTHER -> /\ attempt[t] < MaxAttempt
                   /\ phase' = [phase EXCEPT ![t] = "recovering"]
                   /\ attempt' = [attempt EXCEPT ![t] = @ + 1]
                   /\ UNCHANGED lease
  /\ UNCHANGED <<effects, open, passed, worker, pending, applied, byKey, finalBy>>

Next == \E t \in Tasks :
  \/ \E k \in Keys : Submit(t, k)
  \/ Start(t) \/ Execute(t) \/ Recover(t) \/ Resolve(t) \/ Cancel(t)
  \/ \E w \in worker[t] :
       \/ \E c \in Classes : Propose(t, w, c)
       \/ Observe(t, w) \/ Verify(t, w) \/ Accept(t, w) \/ Fail(t, w)
       \/ Crash(t, w) \/ Reconcile(t, w)
Spec == Init /\ [][Next]_vars

TypeOK ==
  /\ phase \in [Tasks -> Phases]
  /\ attempt \in [Tasks -> 0..MaxAttempt]
  /\ effects \in [Tasks -> 0..MaxEffect]
  /\ open \in [Tasks -> Classes \cup {None}]
  /\ lease \in Tasks \cup {None}
SuccessGate == \A t \in Tasks : phase[t] = "succeeded" => passed[t] /\ open[t] = None /\ ~cancelling[t]
NoDuplicateEffect == \A t \in Tasks : open[t] \in {"reconcilable", "uncertain"} => applied[t] <= 1
ExclusiveLease == \A t \in Tasks :
  phase[t] \in {"running", "verifying", "recovering"} => lease = t
KeysUnique == \A j, k \in Keys : j # k /\ byKey[j] # None => byKey[j] # byKey[k]
TerminalStable == [][\A t \in Tasks : phase[t] \in Terminal => phase'[t] = phase[t]]_vars
\* Only the current attempt's worker can finish a task.
NoStaleFinalize == \A t \in Tasks : phase[t] \in {"succeeded", "failed"} => finalBy[t] = attempt[t]
Symmetry == Permutations(Tasks) \cup Permutations(Keys)
\* Reachability witnesses: each must be VIOLATED, proving the state is reached.
NeverSucceeds == \A t \in Tasks : phase[t] # "succeeded"
NeverCancelsMidEffect == \A t \in Tasks : ~(cancelling[t] /\ phase[t] = "recovering")
NeverBlockedAfterEffect == \A t \in Tasks : ~(phase[t] = "blocked" /\ applied[t] = 1)
=============================================================================
