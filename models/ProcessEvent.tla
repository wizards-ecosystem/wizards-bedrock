---------------------------- MODULE ProcessEvent ----------------------------
\* Epoch publication and list wake are separate operations. Enqueue and wake
\* serialize on the same list lock. Call.tla and the wake-state proof cover
\* the underlying calls and thread transitions.
EXTENDS Naturals

CONSTANT Recheck
ASSUME Recheck \in BOOLEAN

Workers == 1..2
Epochs == 1..3
VARIABLES epoch, seen, phase, pending, alive
vars == <<epoch, seen, phase, pending, alive>>

Init ==
    /\ epoch = 1
    /\ seen = [i \in Workers |-> 0]
    /\ phase = [i \in Workers |-> "running"]
    /\ pending = {}
    /\ alive = TRUE

Observe(i) ==
    /\ alive /\ phase[i] = "running"
    /\ seen' = [seen EXCEPT ![i] = epoch]
    /\ phase' = [phase EXCEPT ![i] = "checking"]
    /\ UNCHANGED <<epoch, pending, alive>>

Register(i) ==
    /\ alive /\ phase[i] = "checking"
    /\ phase' = [phase EXCEPT ![i] = IF Recheck /\ seen[i] # epoch
                                         THEN "running" ELSE "linked"]
    /\ UNCHANGED <<epoch, seen, pending, alive>>

Publish ==
    /\ alive /\ epoch < 3
    /\ epoch' = epoch + 1
    /\ pending' = pending \cup {epoch'}
    /\ UNCHANGED <<seen, phase, alive>>

Wake(e) ==
    /\ e \in pending
    /\ pending' = pending \ {e}
    /\ phase' = [i \in Workers |-> IF phase[i] = "linked" THEN "running" ELSE phase[i]]
    /\ UNCHANGED <<epoch, seen, alive>>

Timeout(i) ==
    /\ phase[i] = "linked"
    /\ phase' = [phase EXCEPT ![i] = "running"]
    /\ UNCHANGED <<epoch, seen, pending, alive>>

Stop ==
    /\ alive
    /\ alive' = FALSE
    /\ phase' = [i \in Workers |-> "running"]
    /\ UNCHANGED <<epoch, seen, pending>>

Next ==
    \/ Publish \/ Stop
    \/ \E i \in Workers: Observe(i) \/ Register(i) \/ Timeout(i)
    \/ \E e \in Epochs: Wake(e)

Spec == Init /\ [][Next]_vars
NoLostSignal ==
    \A i \in Workers: phase[i] = "linked" =>
        alive /\ (seen[i] = epoch \/ \E e \in pending: e > seen[i])
TypeOK ==
    /\ epoch \in Epochs /\ seen \in [Workers -> 0..3]
    /\ phase \in [Workers -> {"running", "checking", "linked"}]
    /\ pending \subseteq Epochs /\ alive \in BOOLEAN
=============================================================================
