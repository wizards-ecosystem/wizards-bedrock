------------------------------ MODULE PinPerCpu ------------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS Cpus, Generations, RecheckState, RecheckGeneration, WaitForPin

ASSUME Cpus # {} /\ IsFiniteSet(Cpus)
ASSUME Generations \in Nat \ {0}
ASSUME {RecheckState, RecheckGeneration, WaitForPin} \subseteq BOOLEAN

Names == 0..(Generations - 1)
Empty == Generations
Admissions == {"ordinary", "helper"}
Admits(kind, state) == state = "Live" \/ (kind = "helper" /\ state = "Dying")

VARIABLES generation, worldState, reused, scanned, atClose, pc, expected, kind, slot

vars == <<generation, worldState, reused, scanned, atClose, pc, expected, kind, slot>>

Init ==
    /\ generation = 0
    /\ worldState = "Live"
    /\ reused = {}
    /\ scanned = {}
    /\ atClose = {}
    /\ pc = [cpu \in Cpus |-> "idle"]
    /\ expected = [cpu \in Cpus |-> 0]
    /\ kind = [cpu \in Cpus |-> "ordinary"]
    /\ slot = [cpu \in Cpus |-> Empty]

Load(cpu, admission) ==
    /\ pc[cpu] = "idle"
    /\ Admits(admission, worldState)
    /\ pc' = [pc EXCEPT ![cpu] = "loaded"]
    /\ expected' = [expected EXCEPT ![cpu] = generation]
    /\ kind' = [kind EXCEPT ![cpu] = admission]
    /\ UNCHANGED <<generation, worldState, reused, scanned, atClose, slot>>

Publish(cpu) ==
    /\ pc[cpu] = "loaded"
    /\ pc' = [pc EXCEPT ![cpu] = "published"]
    /\ slot' = [slot EXCEPT ![cpu] = expected[cpu]]
    /\ UNCHANGED <<generation, worldState, reused, scanned, atClose, expected, kind>>

CheckState(cpu) ==
    /\ pc[cpu] = "published"
    /\ IF ~RecheckState \/ Admits(kind[cpu], worldState)
        THEN /\ pc' = [pc EXCEPT ![cpu] = "allowed"]
             /\ UNCHANGED slot
        ELSE /\ pc' = [pc EXCEPT ![cpu] = "idle"]
             /\ slot' = [slot EXCEPT ![cpu] = Empty]
    /\ UNCHANGED <<generation, worldState, reused, scanned, atClose, expected, kind>>

CheckGeneration(cpu) ==
    /\ pc[cpu] = "allowed"
    /\ IF ~RecheckGeneration \/ expected[cpu] = generation
        THEN /\ pc' = [pc EXCEPT ![cpu] = "pinned"]
             /\ UNCHANGED slot
        ELSE /\ pc' = [pc EXCEPT ![cpu] = "idle"]
             /\ slot' = [slot EXCEPT ![cpu] = Empty]
    /\ UNCHANGED <<generation, worldState, reused, scanned, atClose, expected, kind>>

Unpin(cpu) ==
    /\ pc[cpu] = "pinned"
    /\ pc' = [pc EXCEPT ![cpu] = "idle"]
    /\ slot' = [slot EXCEPT ![cpu] = Empty]
    /\ UNCHANGED <<generation, worldState, reused, scanned, atClose, expected, kind>>

Kill ==
    /\ worldState = "Live"
    /\ worldState' = "Dying"
    /\ UNCHANGED <<generation, reused, scanned, atClose, pc, expected, kind, slot>>

Close ==
    /\ worldState = "Dying"
    /\ worldState' = "Closed"
    /\ atClose' = {cpu \in Cpus: pc[cpu] \in {"allowed", "pinned"}}
    /\ UNCHANGED <<generation, reused, scanned, pc, expected, kind, slot>>

Scan(cpu) ==
    /\ worldState = "Closed"
    /\ cpu \notin scanned
    /\ ~WaitForPin \/ slot[cpu] # generation
    /\ scanned' = scanned \cup {cpu}
    /\ UNCHANGED <<generation, worldState, reused, atClose, pc, expected, kind, slot>>

Dissolve ==
    /\ worldState = "Closed"
    /\ scanned = Cpus
    /\ generation \notin reused
    /\ reused' = reused \cup {generation}
    /\ UNCHANGED <<generation, worldState, scanned, atClose, pc, expected, kind, slot>>

Retire ==
    /\ worldState = "Closed"
    /\ generation \in reused
    /\ generation + 1 \in Names
    /\ generation' = generation + 1
    /\ worldState' = "Free"
    /\ scanned' = {}
    /\ atClose' = {}
    /\ UNCHANGED <<reused, pc, expected, kind, slot>>

Create ==
    /\ worldState = "Free"
    /\ worldState' = "Live"
    /\ UNCHANGED <<generation, reused, scanned, atClose, pc, expected, kind, slot>>

Advance(cpu) == Publish(cpu) \/ CheckState(cpu) \/ CheckGeneration(cpu) \/ Unpin(cpu)

Next ==
    \/ \E cpu \in Cpus: (\E admission \in Admissions: Load(cpu, admission)) \/ Advance(cpu) \/ Scan(cpu)
    \/ Kill \/ Close \/ Dissolve \/ Retire \/ Create

Spec == Init /\ [][Next]_vars
    /\ \A cpu \in Cpus: WF_vars(Advance(cpu)) /\ WF_vars(Scan(cpu))
    /\ WF_vars(Dissolve)

TypeOK ==
    /\ generation \in Names
    /\ worldState \in {"Free", "Live", "Dying", "Closed"}
    /\ reused \subseteq Names
    /\ scanned \subseteq Cpus
    /\ atClose \subseteq Cpus
    /\ pc \in [Cpus -> {"idle", "loaded", "published", "allowed", "pinned"}]
    /\ expected \in [Cpus -> Names]
    /\ kind \in [Cpus -> Admissions]
    /\ slot \in [Cpus -> Names \cup {Empty}]

SlotMatches == \A cpu \in Cpus:
    slot[cpu] = IF pc[cpu] \in {"idle", "loaded"} THEN Empty ELSE expected[cpu]

NoReuseWhilePinned == \A cpu \in Cpus: pc[cpu] = "pinned" => expected[cpu] \notin reused

NoLatePins == worldState = "Closed" =>
    {cpu \in Cpus: pc[cpu] = "pinned" /\ expected[cpu] = generation} \subseteq atClose

ClosedWorldsDrain == \A name \in Names:
    (generation = name /\ worldState = "Closed") ~> (name \in reused)

=============================================================================
