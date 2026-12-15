------------------------------ MODULE Freeze ------------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "Partial", "ActiveSpawn", "BusyRing",
                     "NoRecheck", "MissedStop", "StaleWake",
                     "ResumeDuringCapture", "UnparkDuringCapture", "FailedGuard"}

Threads == 1..2
Epochs == 0..2
Waiting == {"testing", "joining", "linked", "asleep"}

VARIABLES mode, phase, busy, spawning, child, count, seen, epoch, wakes, stopping,
          capture, guarded
world == <<mode, phase, busy, spawning, child, count, seen, epoch, wakes, stopping>>
vars == <<world, capture, guarded>>

Init ==
    /\ mode = "gathering"
    /\ phase = [i \in Threads |-> IF i = 1 THEN "running" ELSE "free"]
    /\ busy = {} /\ spawning = {} /\ child = FALSE
    /\ count = 0 /\ seen = [i \in Threads |-> 0]
    /\ epoch = 0 /\ wakes = {} /\ stopping = {}
    /\ capture = "idle" /\ guarded = FALSE

Charged == {i \in Threads: phase[i] # "free"}
Current == {i \in Threads: phase[i] \in Waiting /\ seen[i] = epoch}

At(i, next) == phase' = [phase EXCEPT ![i] = next]

\* A spawn can still hold its reservation after publishing a runnable thread.
Spawn(i) ==
    /\ mode = "gathering"
    /\ \/ /\ phase[i] = "free" /\ i \notin spawning
          /\ spawning' = spawning \cup {i} /\ UNCHANGED phase
       \/ /\ phase[i] = "free" /\ i \in spawning
          /\ At(i, "starting") /\ UNCHANGED spawning
       \/ /\ phase[i] = "starting" /\ At(i, "running") /\ UNCHANGED spawning
       \/ /\ i \in spawning /\ phase[i] # "starting"
          /\ spawning' = spawning \ {i} /\ UNCHANGED phase
    /\ UNCHANGED <<mode, busy, child, count, seen, epoch, wakes, stopping>>

Credit(i) ==
    /\ phase[i] \in {"starting", "running"} /\ i \notin busy
    /\ At(i, "free")
    /\ UNCHANGED <<mode, busy, spawning, child, count, seen, epoch, wakes, stopping>>

\* Even a child with no threads uses a descendant debit.
Child ==
    /\ mode = "gathering" /\ child' = ~child
    /\ UNCHANGED <<mode, phase, busy, spawning, count, seen, epoch, wakes, stopping>>

Ring(i) ==
    /\ mode = "gathering" /\ phase[i] = "running"
    /\ busy' = IF i \in busy THEN busy \ {i} ELSE busy \cup {i}
    /\ UNCHANGED <<mode, phase, spawning, child, count, seen, epoch, wakes, stopping>>

Arrive(i) ==
    /\ mode = "gathering" /\ phase[i] = "running"
    /\ i \notin busy \/ Mutation = "BusyRing"
    /\ At(i, "testing") /\ count' = count + 1
    /\ seen' = [seen EXCEPT ![i] = epoch]
    /\ UNCHANGED <<mode, busy, spawning, child, epoch, wakes, stopping>>

Freeze ==
    /\ mode = "gathering" /\ count > 0 /\ ~child
    /\ spawning = {} \/ Mutation = "ActiveSpawn"
    /\ count = Cardinality(Charged) \/ Mutation = "Partial"
    /\ mode' = "frozen"
    /\ UNCHANGED <<phase, busy, spawning, child, count, seen, epoch, wakes, stopping>>

Resume ==
    /\ mode = "frozen" /\ epoch < 2
    /\ ~guarded \/ Mutation = "ResumeDuringCapture"
    /\ mode' = "gathering" /\ count' = 0
    /\ epoch' = epoch + 1 /\ wakes' = wakes \cup {epoch'}
    /\ UNCHANGED <<phase, busy, spawning, child, seen, stopping>>

BeginCapture ==
    /\ mode = "frozen" /\ ~guarded
    /\ guarded' = TRUE /\ capture' = "reading"
    /\ UNCHANGED world

CheckCapture ==
    /\ capture = "reading"
    /\ capture' = "failed" \/ (mode = "frozen" /\ capture' = "publishing")
    /\ UNCHANGED <<world, guarded>>

DropGuard ==
    /\ capture \in {"failed", "publishing"}
    /\ capture' = "idle" /\ guarded' = (Mutation = "FailedGuard" /\ capture = "failed")
    /\ UNCHANGED world

\* The waiting thread tests the epoch again under the list lock, then death after linking.
Step(i) ==
    /\ \/ /\ phase[i] = "testing"
          /\ mode # "dying" \/ ~guarded \/ seen[i] # epoch \/ Mutation = "UnparkDuringCapture"
          /\ At(i, IF mode = "dying" \/ seen[i] # epoch THEN "running" ELSE "joining")
       \/ /\ phase[i] = "joining"
          /\ At(i, IF seen[i] # epoch /\ Mutation # "NoRecheck" THEN "testing" ELSE "linked")
       \/ /\ phase[i] = "linked"
          /\ At(i, IF mode = "dying" /\ Mutation # "MissedStop" THEN "testing" ELSE "asleep")
    /\ UNCHANGED <<mode, busy, spawning, child, count, seen, epoch, wakes, stopping>>

\* A delayed wake can drain the next epoch's wait list.
Wake(e) ==
    /\ e \in wakes /\ wakes' = wakes \ {e}
    /\ phase' = [i \in Threads |->
           IF phase[i] \in {"linked", "asleep"}
           THEN IF Mutation = "StaleWake" THEN "running" ELSE "testing"
           ELSE phase[i]]
    /\ UNCHANGED <<mode, busy, spawning, child, count, seen, epoch, stopping>>

Kill ==
    /\ mode # "dying" /\ mode' = "dying" /\ stopping' = Threads
    /\ UNCHANGED <<phase, busy, spawning, child, count, seen, epoch, wakes>>

Stop(i) ==
    /\ i \in stopping /\ stopping' = stopping \ {i}
    /\ At(i, IF phase[i] \in {"linked", "asleep"} THEN "testing" ELSE phase[i])
    /\ UNCHANGED <<mode, busy, spawning, child, count, seen, epoch, wakes>>

WorldStep ==
    \/ Freeze \/ Resume \/ Child \/ Kill
    \/ \E i \in Threads: Spawn(i) \/ Credit(i) \/ Ring(i) \/ Arrive(i) \/ Step(i) \/ Stop(i)
    \/ \E e \in Epochs: Wake(e)

Next ==
    \/ WorldStep /\ UNCHANGED <<capture, guarded>>
    \/ BeginCapture \/ CheckCapture \/ DropGuard

Spec ==
    /\ Init /\ [][Next]_vars /\ WF_vars(CheckCapture) /\ WF_vars(DropGuard)
    /\ \A i \in Threads: WF_world(Step(i)) /\ WF_world(Stop(i))
    /\ \A e \in Epochs: WF_world(Wake(e))

StableCut ==
    mode = "frozen" =>
        /\ Charged # {} /\ Charged = Current
        /\ spawning = {} /\ ~child /\ busy = {}

ExactArrivals == mode # "dying" => count = Cardinality(Current)

GuardOwned == guarded = (capture # "idle")
StableCapture == guarded =>
    /\ mode \in {"frozen", "dying"} /\ Charged # {} /\ Charged = Current
    /\ count = Cardinality(Current)
    /\ spawning = {} /\ ~child /\ busy = {}

GuardCleared == guarded ~> ~guarded

NoLostWake ==
    \A i \in Threads: phase[i] = "asleep" =>
        IF mode = "dying" THEN i \in stopping
        ELSE seen[i] = epoch \/ \E e \in wakes: e > seen[i]

ReleasedLeaves ==
    \A i \in Threads, e \in Epochs:
        LET waiting == phase[i] \in Waiting /\ seen[i] = e
        IN (waiting /\ (mode = "dying" \/ epoch # e)) ~> ~waiting

=============================================================================
