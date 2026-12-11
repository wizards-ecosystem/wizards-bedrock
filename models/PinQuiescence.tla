---------------------------- MODULE PinQuiescence ----------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS Cpus, Generations, LastSequence, WaitForQuiescence

ASSUME Cpus # {} /\ IsFiniteSet(Cpus)
ASSUME Generations \in Nat \ {0}
ASSUME LastSequence \in Nat /\ LastSequence % 2 = 0
ASSUME WaitForQuiescence \in BOOLEAN

Names == 0..(Generations - 1)
NoSnapshot == LastSequence + 1
Admissions == {"ordinary", "helper"}
Admits(kind, state) == state = "Live" \/ (kind = "helper" /\ state = "Dying")

VARIABLES generation, worldState, reused, sequence, snapshot, drained, pc, name, admission

vars == <<generation, worldState, reused, sequence, snapshot, drained, pc, name, admission>>

Init ==
    /\ generation = 0
    /\ worldState = "Live"
    /\ reused = {}
    /\ sequence = [cpu \in Cpus |-> 0]
    /\ snapshot = [cpu \in Cpus |-> NoSnapshot]
    /\ drained = {}
    /\ pc = [cpu \in Cpus |-> "idle"]
    /\ name = [cpu \in Cpus |-> 0]
    /\ admission = [cpu \in Cpus |-> "ordinary"]

Load(cpu, kind) ==
    /\ pc[cpu] = "idle"
    /\ sequence[cpu] < LastSequence
    /\ Admits(kind, worldState)
    /\ pc' = [pc EXCEPT ![cpu] = "loaded"]
    /\ name' = [name EXCEPT ![cpu] = generation]
    /\ admission' = [admission EXCEPT ![cpu] = kind]
    /\ UNCHANGED <<generation, worldState, reused, sequence, snapshot, drained>>

Enter(cpu) ==
    /\ pc[cpu] = "loaded"
    /\ sequence' = [sequence EXCEPT ![cpu] = @ + 1]
    /\ pc' = [pc EXCEPT ![cpu] = "entered"]
    /\ UNCHANGED <<generation, worldState, reused, snapshot, drained, name, admission>>

EnterOtherWorld(cpu) ==
    /\ pc[cpu] = "idle"
    /\ sequence[cpu] < LastSequence
    /\ sequence' = [sequence EXCEPT ![cpu] = @ + 1]
    /\ pc' = [pc EXCEPT ![cpu] = "other"]
    /\ UNCHANGED <<generation, worldState, reused, snapshot, drained, name, admission>>

CheckState(cpu) ==
    /\ pc[cpu] = "entered"
    /\ IF Admits(admission[cpu], worldState)
        THEN /\ pc' = [pc EXCEPT ![cpu] = "allowed"]
             /\ UNCHANGED sequence
        ELSE /\ pc' = [pc EXCEPT ![cpu] = "idle"]
             /\ sequence' = [sequence EXCEPT ![cpu] = @ + 1]
    /\ UNCHANGED <<generation, worldState, reused, snapshot, drained, name, admission>>

CheckGeneration(cpu) ==
    /\ pc[cpu] = "allowed"
    /\ IF name[cpu] = generation
        THEN /\ pc' = [pc EXCEPT ![cpu] = "pinned"]
             /\ UNCHANGED sequence
        ELSE /\ pc' = [pc EXCEPT ![cpu] = "idle"]
             /\ sequence' = [sequence EXCEPT ![cpu] = @ + 1]
    /\ UNCHANGED <<generation, worldState, reused, snapshot, drained, name, admission>>

Unpin(cpu) ==
    /\ pc[cpu] \in {"pinned", "other"}
    /\ pc' = [pc EXCEPT ![cpu] = "idle"]
    /\ sequence' = [sequence EXCEPT ![cpu] = @ + 1]
    /\ UNCHANGED <<generation, worldState, reused, snapshot, drained, name, admission>>

Kill ==
    /\ worldState = "Live"
    /\ worldState' = "Dying"
    /\ UNCHANGED <<generation, reused, sequence, snapshot, drained, pc, name, admission>>

Close ==
    /\ worldState = "Dying"
    /\ worldState' = "Closed"
    /\ UNCHANGED <<generation, reused, sequence, snapshot, drained, pc, name, admission>>

Snapshot(cpu) ==
    /\ worldState = "Closed"
    /\ snapshot[cpu] = NoSnapshot
    /\ snapshot' = [snapshot EXCEPT ![cpu] = sequence[cpu]]
    /\ UNCHANGED <<generation, worldState, reused, sequence, drained, pc, name, admission>>

ObserveQuiescence(cpu) ==
    /\ worldState = "Closed"
    /\ cpu \notin drained
    /\ snapshot[cpu] # NoSnapshot
    /\ ~WaitForQuiescence \/ snapshot[cpu] % 2 = 0 \/ sequence[cpu] # snapshot[cpu]
    /\ drained' = drained \cup {cpu}
    /\ UNCHANGED <<generation, worldState, reused, sequence, snapshot, pc, name, admission>>

Dissolve ==
    /\ worldState = "Closed"
    /\ drained = Cpus
    /\ generation \notin reused
    /\ reused' = reused \cup {generation}
    /\ UNCHANGED <<generation, worldState, sequence, snapshot, drained, pc, name, admission>>

Retire ==
    /\ worldState = "Closed"
    /\ generation \in reused
    /\ generation + 1 \in Names
    /\ generation' = generation + 1
    /\ worldState' = "Free"
    /\ snapshot' = [cpu \in Cpus |-> NoSnapshot]
    /\ drained' = {}
    /\ UNCHANGED <<reused, sequence, pc, name, admission>>

Create ==
    /\ worldState = "Free"
    /\ worldState' = "Live"
    /\ UNCHANGED <<generation, reused, sequence, snapshot, drained, pc, name, admission>>

Advance(cpu) == Enter(cpu) \/ CheckState(cpu) \/ CheckGeneration(cpu) \/ Unpin(cpu)

Next ==
    \/ \E cpu \in Cpus:
        \/ \E kind \in Admissions: Load(cpu, kind)
        \/ Advance(cpu) \/ EnterOtherWorld(cpu) \/ Snapshot(cpu) \/ ObserveQuiescence(cpu)
    \/ Kill \/ Close \/ Dissolve \/ Retire \/ Create

Spec == Init /\ [][Next]_vars
    /\ \A cpu \in Cpus: WF_vars(Advance(cpu)) /\ WF_vars(Snapshot(cpu)) /\ WF_vars(ObserveQuiescence(cpu))
    /\ WF_vars(Dissolve)

TypeOK ==
    /\ generation \in Names
    /\ worldState \in {"Free", "Live", "Dying", "Closed"}
    /\ reused \subseteq Names
    /\ sequence \in [Cpus -> 0..LastSequence]
    /\ snapshot \in [Cpus -> 0..NoSnapshot]
    /\ drained \subseteq Cpus
    /\ pc \in [Cpus -> {"idle", "loaded", "entered", "allowed", "pinned", "other"}]
    /\ name \in [Cpus -> Names]
    /\ admission \in [Cpus -> Admissions]

SequenceMatches == \A cpu \in Cpus:
    (sequence[cpu] % 2 = 0) <=> (pc[cpu] \in {"idle", "loaded"})

NoReuseWhilePinned == \A cpu \in Cpus:
    pc[cpu] = "pinned" => name[cpu] \notin reused

ClosedWorldsDrain == \A world \in Names:
    (generation = world /\ worldState = "Closed") ~> (world \in reused)

=============================================================================
