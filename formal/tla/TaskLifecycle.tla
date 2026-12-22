-------------------------- MODULE TaskLifecycle --------------------------
EXTENDS TLC
VARIABLE state, accepted
vars == <<state, accepted>>
Init == /\ state = "queued" /\ accepted = FALSE
Start == /\ state = "queued" /\ state' = "running" /\ UNCHANGED accepted
Accept == /\ state = "running" /\ state' = "succeeded" /\ accepted' = TRUE
Cancel == /\ state \in {"queued", "running"} /\ state' = "cancelled" /\ UNCHANGED accepted
Next == Start \/ Accept \/ Cancel
Spec == Init /\ [][Next]_vars
TypeOK == /\ state \in {"queued", "running", "succeeded", "cancelled"} /\ accepted \in BOOLEAN
SuccessGate == state = "succeeded" => accepted
TerminalStable == []((state \in {"succeeded", "cancelled"}) => UNCHANGED state)
=============================================================================
