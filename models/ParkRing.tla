----------------------------- MODULE ParkRing -----------------------------
CONSTANT Mutation
ASSUME Mutation \in {"none", "LateEligibility"}

VARIABLES caller, sibling, drained
vars == <<caller, sibling, drained>>

Init ==
    /\ caller = "running" /\ sibling = "running"
    /\ drained = TRUE

Eligible == sibling = "departed"
SiblingCharged == sibling \in {"running", "exited"}

Checkpoint ==
    /\ \/ /\ caller = "running"
          /\ Eligible \/ Mutation = "LateEligibility"
          /\ caller' = "observing"
       \/ /\ caller = "observing"
          /\ caller' = IF drained THEN "committing" ELSE "running"
       \/ /\ caller = "committing"
          /\ caller' = IF Eligible THEN "saved" ELSE "running"
       \/ /\ caller = "saved" /\ caller' = "parked"
    /\ UNCHANGED <<sibling, drained>>

Freeze ==
    /\ caller = "parked" /\ ~SiblingCharged
    /\ caller' = "frozen"
    /\ UNCHANGED <<sibling, drained>>

Sibling ==
    /\ \/ /\ sibling = "running" /\ sibling' = "exited"
       \/ /\ sibling = "exited" /\ sibling' = "credited"
       \/ /\ sibling = "credited" /\ sibling' = "departed"
       \/ /\ sibling = "departed" /\ caller = "running" /\ sibling' = "running"
    /\ UNCHANGED <<caller, drained>>

Publish ==
    /\ sibling = "running" /\ drained
    /\ drained' = FALSE
    /\ UNCHANGED <<caller, sibling>>

Drain ==
    /\ caller = "running" /\ ~drained
    /\ drained' = TRUE
    /\ UNCHANGED <<caller, sibling>>

Next == Checkpoint \/ Freeze \/ Sibling \/ Publish \/ Drain
Spec == Init /\ [][Next]_vars

FrozenDrained == caller = "frozen" => drained
===========================================================================
