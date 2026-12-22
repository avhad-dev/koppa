inductive State where
  | queued | running | succeeded | cancelled
  deriving DecidableEq, Repr
inductive Command where
  | start | accept | cancel
  deriving DecidableEq, Repr
def decide : State → Command → Option State
  | .queued, .start => some .running
  | .running, .accept => some .succeeded
  | .queued, .cancel => some .cancelled
  | .running, .cancel => some .cancelled
  | _, _ => none
def terminal : State → Bool
  | .succeeded | .cancelled => true
  | _ => false
theorem terminal_rejects (s : State) (c : Command)
    (h : terminal s = true) : decide s c = none := by
  cases s <;> cases c <;> simp_all [terminal, decide]
#print axioms terminal_rejects
