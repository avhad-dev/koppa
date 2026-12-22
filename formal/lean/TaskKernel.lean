/-
FP-01 executable reference model. Mirrors `crates/domain/src/lib.rs`.
Proofs here are about this model; agreement with Rust is tested on a bounded
domain and on generated traces by `scripts/conformance`, not proved.
-/
namespace Koppa

inductive Phase where
  | queued | running | blocked | paused | recovering | verifying
  | succeeded | failed | cancelled
  deriving DecidableEq, Repr

inductive Class where
  | pure | read | idempotent | reconcilable | uncertain
  deriving DecidableEq, Repr

inductive Finding where
  | applied | notApplied | unknown
  deriving DecidableEq, Repr

structure Task where
  phase : Phase
  attempt : Nat
  effects : Nat
  opened : Option Class
  cancelling : Bool
  criteria : Nat
  deriving DecidableEq, Repr

inductive Command where
  | start | pause | resume | recover | cancel
  | propose (attempt : Nat) (cls : Class)
  | deny (attempt : Nat)
  | observe (attempt effect : Nat) (known : Bool)
  | reconcile (attempt effect : Nat) (finding : Finding)
  | resolve (effect : Nat) (applied : Bool)
  | verify (attempt : Nat)
  | accept (attempt passed : Nat)
  | fail (attempt : Nat)
  | block (attempt : Nat)
  deriving DecidableEq, Repr

inductive Intent where
  | none | execute (effect : Nat) | reconcile (effect : Nat) | check
  deriving DecidableEq, Repr

inductive Rejection where
  | terminal | staleAttempt | wrongPhase | effectOpen | wrongEffect | acceptanceUnmet
  deriving DecidableEq, Repr

abbrev Outcome := Except Rejection (Task × Intent)

def terminal : Phase → Bool
  | .succeeded | .failed | .cancelled => true
  | _ => false

def Command.attempt? : Command → Option Nat
  | .propose a _ | .deny a | .observe a _ _ | .reconcile a _ _
  | .verify a | .accept a _ | .fail a | .block a => some a
  | _ => none

def settle (t : Task) : Finding → Task × Intent
  | .unknown => ({ t with phase := .blocked }, .none)
  | .applied =>
    if t.cancelling then ({ t with phase := .cancelled, opened := none }, .none)
    else ({ t with phase := .running, opened := none }, .none)
  | .notApplied =>
    if t.cancelling then ({ t with phase := .cancelled, opened := none }, .none)
    else ({ t with phase := .running }, .execute t.effects)

/-- Reject unless `phase` is allowed and no effect is open. -/
def idle (t : Task) (phases : List Phase) (r : Task × Intent) : Outcome :=
  if t.phase ∉ phases then .error .wrongPhase
  else if t.opened.isSome then .error .effectOpen
  else .ok r

/-- Reject unless `phase` matches and `effect` is the open one. -/
def onEffect (t : Task) (phase : Phase) (effect : Nat) (r : Task × Intent) : Outcome :=
  if t.phase ≠ phase then .error .wrongPhase
  else if t.opened.isNone ∨ effect ≠ t.effects then .error .wrongEffect
  else .ok r

def recover (t : Task) : Task × Intent :=
  let n := { t with attempt := t.attempt + 1 }
  match t.opened with
  | none => if t.phase = .verifying then (n, .check) else ({ n with phase := .running }, .none)
  | some .reconcilable => ({ n with phase := .recovering }, .reconcile t.effects)
  | some .uncertain => settle n .unknown
  | some _ => settle n .notApplied

def apply (t : Task) : Command → Outcome
  | .start => idle t [.queued] ({ t with phase := .running, attempt := t.attempt + 1 }, .none)
  | .pause => idle t [.queued, .running] ({ t with phase := .paused }, .none)
  | .resume => idle t [.paused, .blocked] ({ t with phase := .running, attempt := t.attempt + 1 }, .none)
  | .recover =>
    if t.phase ∉ [Phase.running, .verifying, .recovering] then .error .wrongPhase
    else .ok (recover t)
  | .cancel =>
    if t.opened.isNone then .ok ({ t with phase := .cancelled, cancelling := true }, .none)
    else if t.phase = .blocked then .ok ({ t with cancelling := true }, .none)
    else .ok ({ t with phase := .recovering, cancelling := true, attempt := t.attempt + 1 }, .none)
  | .propose _ c =>
    idle t [.running] ({ t with effects := t.effects + 1, opened := some c }, .execute (t.effects + 1))
  | .deny _ => idle t [.running] (t, .none)
  | .observe _ e known =>
    onEffect t .running e
      (if known then ({ t with opened := none }, .none) else ({ t with phase := .blocked }, .none))
  | .reconcile _ e f => onEffect t .recovering e (settle t f)
  | .resolve e applied =>
    onEffect t .blocked e
      (settle { t with attempt := t.attempt + 1 } (if applied then .applied else .notApplied))
  | .verify _ => idle t [.running] ({ t with phase := .verifying }, .check)
  | .accept _ passed =>
    match idle t [.verifying] ({ t with phase := .succeeded }, .none) with
    | .error r => .error r
    | .ok r => if t.criteria = 0 ∨ passed ≠ t.criteria then .error .acceptanceUnmet else .ok r
  | .fail _ => idle t [.running, .verifying] ({ t with phase := .failed }, .none)
  | .block _ => idle t [.running, .verifying] ({ t with phase := .blocked }, .none)

def stale (t : Task) (c : Command) : Bool :=
  match c.attempt? with
  | some a => a != t.attempt
  | none => false

def decide (t : Task) (c : Command) : Outcome :=
  if terminal t.phase then .error .terminal
  else if stale t c then .error .staleAttempt
  else apply t c

/-! ## Theorems (all states, unbounded attempts and effects) -/

theorem terminal_rejects (t : Task) (c : Command) (h : terminal t.phase = true) :
    decide t c = .error .terminal := by
  simp [Koppa.decide, h]

theorem stale_rejects (t : Task) (c : Command) (ht : terminal t.phase = false)
    (h : stale t c = true) : decide t c = .error .staleAttempt := by
  simp [Koppa.decide, ht, h]

theorem settle_not_succeeded (t : Task) (f : Finding) : (settle t f).1.phase ≠ .succeeded := by
  cases f <;> simp [settle] <;> split <;> simp

theorem recover_not_succeeded (t : Task) (_h : t.phase ≠ .succeeded) :
    (recover t).1.phase ≠ .succeeded := by
  unfold recover
  split
  · split <;> simp_all
  · simp
  · exact settle_not_succeeded _ _
  · exact settle_not_succeeded _ _

theorem idle_ok {t : Task} {ps : List Phase} {r r' : Task × Intent}
    (h : idle t ps r = .ok r') : r = r' ∧ t.phase ∈ ps ∧ t.opened = none := by
  unfold idle at h
  split at h
  · cases h
  · split at h
    · cases h
    · cases h
      refine ⟨rfl, ?_, ?_⟩
      · simp_all
      · simp_all

theorem onEffect_ok {t : Task} {p : Phase} {e : Nat} {r r' : Task × Intent}
    (h : onEffect t p e r = .ok r') : r = r' ∧ t.phase = p ∧ e = t.effects := by
  unfold onEffect at h
  split at h
  · cases h
  · split at h
    · cases h
    · cases h; simp_all

/-- Success needs a current-attempt accept with every (nonzero) criterion passed. -/
theorem success_needs_evidence (t t' : Task) (c : Command) (i : Intent)
    (h : decide t c = .ok (t', i)) (hs : t'.phase = .succeeded) :
    c = .accept t.attempt t.criteria ∧ 0 < t.criteria ∧ t.phase = .verifying ∧ t.opened = none := by
  unfold Koppa.decide at h
  split at h
  · cases h
  rename_i hterm
  split at h
  · cases h
  rename_i hstale
  have hne : t.phase ≠ .succeeded := by
    intro he; simp [he, terminal] at hterm
  cases c <;> simp only [apply] at h
  case accept a passed =>
    split at h
    · cases h
    · rename_i hi
      obtain ⟨_, hp, ho⟩ := idle_ok hi
      split at h
      · cases h
      · rename_i hc
        have ha : a = t.attempt := by simpa [stale, Command.attempt?] using hstale
        have hc' : t.criteria ≠ 0 ∧ passed = t.criteria := by
          constructor
          · intro h0; exact hc (Or.inl h0)
          · exact Classical.byContradiction fun hn => hc (Or.inr hn)
        refine ⟨by rw [ha, hc'.2], Nat.pos_of_ne_zero hc'.1, by simpa using hp, ho⟩
  case recover =>
    split at h
    · cases h
    · injection h with h
      exact absurd (by rw [h]; exact hs) (recover_not_succeeded t hne)
  case cancel =>
    split at h
    · injection h with h; cases h; simp at hs
    · split at h
      · injection h with h; cases h; exact absurd hs hne
      · injection h with h; cases h; simp at hs
  case observe =>
    obtain ⟨hr, _, _⟩ := onEffect_ok h
    split at hr <;> cases hr
    · exact absurd hs hne
    · simp at hs
  case reconcile a e f =>
    obtain ⟨hr, _, _⟩ := onEffect_ok h
    exact absurd (by rw [hr]; exact hs) (settle_not_succeeded t f)
  case resolve e b =>
    obtain ⟨hr, _, _⟩ := onEffect_ok h
    exact absurd (by rw [hr]; exact hs) (settle_not_succeeded _ _)
  all_goals
    obtain ⟨hr, _, _⟩ := idle_ok h
    cases hr
    first
      | exact absurd hs hne
      | simp at hs

/-- Recovery never re-authorizes an uncertain or reconcilable effect by itself. -/
theorem recover_no_blind_replay (t t' : Task) (e : Nat)
    (ho : t.opened = some .uncertain ∨ t.opened = some .reconcilable) :
    decide t .recover ≠ .ok (t', .execute e) := by
  unfold Koppa.decide
  split
  · simp
  split
  · simp
  simp only [apply]
  split
  · simp
  · rcases ho with ho | ho <;> simp [recover, ho, settle]

/-- An uncertain effect blocks on recovery and stays open for the owner. -/
theorem uncertain_blocks (t : Task) (ho : t.opened = some .uncertain) (hp : t.phase = .running) :
    decide t .recover = .ok ({ t with attempt := t.attempt + 1, phase := .blocked }, .none) := by
  simp [Koppa.decide, hp, terminal, stale, Command.attempt?, apply, recover, ho, settle]

/-- At most one effect is open: nothing can be proposed over an open effect. -/
theorem one_effect_open (t : Task) (a : Nat) (cls c : Class) (h : t.opened = some c) :
    ∃ r, decide t (.propose a cls) = .error r := by
  unfold Koppa.decide
  split
  · exact ⟨_, rfl⟩
  split
  · exact ⟨_, rfl⟩
  simp only [apply, idle, h]
  split
  · exact ⟨_, rfl⟩
  · exact ⟨.effectOpen, rfl⟩

#print axioms terminal_rejects
#print axioms stale_rejects
#print axioms success_needs_evidence
#print axioms recover_no_blind_replay
#print axioms uncertain_blocks
#print axioms one_effect_open

/-! ## Canonical output, compared with Rust -/

def Phase.name : Phase → String
  | .queued => "queued" | .running => "running" | .blocked => "blocked" | .paused => "paused"
  | .recovering => "recovering" | .verifying => "verifying" | .succeeded => "succeeded"
  | .failed => "failed" | .cancelled => "cancelled"

def Class.name : Class → String
  | .pure => "pure" | .read => "read" | .idempotent => "idempotent"
  | .reconcilable => "reconcilable" | .uncertain => "uncertain"

def Rejection.name : Rejection → String
  | .terminal => "terminal" | .staleAttempt => "stale_attempt" | .wrongPhase => "wrong_phase"
  | .effectOpen => "effect_open" | .wrongEffect => "wrong_effect"
  | .acceptanceUnmet => "acceptance_unmet"

def Intent.name : Intent → String
  | .none => "none" | .execute e => s!"execute:{e}" | .reconcile e => s!"reconcile:{e}"
  | .check => "check"

def canonical : Outcome → String
  | .error r => s!"reject {r.name}"
  | .ok (t, i) =>
    let o := (t.opened.map Class.name).getD "closed"
    s!"{t.phase.name} {t.attempt} {t.effects} {o} {t.cancelling} {t.criteria} {i.name}"

def phases : List Phase :=
  [.queued, .running, .blocked, .paused, .recovering, .verifying, .succeeded, .failed, .cancelled]
def classes : List Class := [.pure, .read, .idempotent, .reconcilable, .uncertain]
def findings : List Finding := [.applied, .notApplied, .unknown]

def commands : List Command :=
  let fenced := (List.range 3).flatMap fun a =>
    classes.map (.propose a) ++ [.deny a]
    ++ ((List.range 3).flatMap fun e =>
      [false, true].map (.observe a e) ++ findings.map (.reconcile a e))
    ++ [.verify a] ++ (List.range 3).map (.accept a) ++ [.fail a, .block a]
  [.start, .pause, .resume, .recover, .cancel] ++ fenced
  ++ (List.range 3).flatMap fun e => [false, true].map (.resolve e)

def exhaustive : IO Unit := do
  let out ← IO.getStdout
  for phase in phases do
    for attempt in List.range 3 do
      for effects in List.range 3 do
        for opened in Option.none :: classes.map some do
          for cancelling in [false, true] do
            for criteria in List.range 2 do
              let t : Task := { phase, attempt, effects, opened, cancelling, criteria }
              let mut buf := ""
              for c in commands do
                buf := buf ++ canonical (Koppa.decide t c) ++ "\n"
              out.putStr buf

def parse (tag a b c : Nat) : Option Command :=
  match tag with
  | 0 => some .start | 1 => some .pause | 2 => some .resume | 3 => some .recover
  | 4 => some .cancel
  | 5 => classes[b]?.map (.propose a)
  | 6 => some (.deny a)
  | 7 => some (.observe a b (c == 1))
  | 8 => findings[c]?.map (.reconcile a b)
  | 9 => some (.resolve a (b == 1))
  | 10 => some (.verify a) | 11 => some (.accept a b) | 12 => some (.fail a)
  | 13 => some (.block a)
  | _ => none

/-- Reads the Rust trace, recomputes each step and prints the same format. -/
partial def traces (input : IO.FS.Stream) (t : Task) : IO Unit := do
  let line ← input.getLine
  if line.isEmpty then return
  let words := (line.trimAscii.toString.splitOn " ")
  match words with
  | ["reset", n] =>
    IO.println s!"reset {n}"
    traces input { phase := .queued, attempt := 0, effects := 0, opened := none,
                   cancelling := false, criteria := n.toNat! }
  | "cmd" :: tag :: a :: b :: c :: _ =>
    let some cmd := parse tag.toNat! a.toNat! b.toNat! c.toNat!
      | throw (IO.userError s!"bad command: {line}")
    let r := Koppa.decide t cmd
    IO.println s!"cmd {tag} {a} {b} {c} => {canonical r}"
    traces input (match r with | .ok (n, _) => n | .error _ => t)
  | _ => throw (IO.userError s!"bad line: {line}")

end Koppa

def main (args : List String) : IO UInt32 := do
  match args with
  | ["exhaustive"] => Koppa.exhaustive; return 0
  | ["traces"] =>
    Koppa.traces (← IO.getStdin)
      { phase := .queued, attempt := 0, effects := 0, opened := none, cancelling := false, criteria := 0 }
    return 0
  | _ => IO.eprintln "usage: exhaustive | traces"; return 2
