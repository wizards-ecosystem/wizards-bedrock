------------------------------ MODULE Clone ------------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "StaleAcquire", "UncountedRead", "EarlyRelease",
                     "Partial", "FailedEntry", "NoRecheck", "MissedStop"}

Users == 1..2
Processes == 1..2
Readers == {"reading", "aborting", "waking", "ready"}
Released == {"waking", "ready", "live", "dying"}
Killed == {"failed", "dying"}
Linked == {"linked", "asleep"}

VARIABLES handle, generation, refs, backing, phase, thread, stopping
vars == <<handle, generation, refs, backing, phase, thread, stopping>>

Init ==
    /\ handle = "open" /\ generation = 1 /\ refs = 1 /\ backing = 1
    /\ phase = [u \in Users |-> "new"]
    /\ thread = [u \in Users |-> [p \in Processes |-> "absent"]]
    /\ stopping = {}

Move(u, state) == phase' = [phase EXCEPT ![u] = state]
At(u, p, state) == thread' = [thread EXCEPT ![u][p] = state]
Installed(u) == {p \in Processes: thread[u][p] # "absent"}
Reachable(u) == {p \in Installed(u): thread[u][p] # "flushed"}

\* Reuse the slot immediately on the last release. Only generation one owns this backing.
DropReference ==
    /\ generation' = IF refs = 1 THEN 2 ELSE generation
    /\ refs' = IF refs = 1 THEN 1 ELSE refs - 1
    /\ backing' = IF refs = 1 /\ generation = 1 THEN backing - 1 ELSE backing

Close ==
    /\ handle = "open" /\ handle' = "closing"
    /\ UNCHANGED <<generation, refs, backing, phase, thread, stopping>>

ReleaseHandle ==
    /\ handle = "closing" /\ handle' = "closed" /\ DropReference
    /\ UNCHANGED <<phase, thread, stopping>>

Resolve(u) ==
    /\ phase[u] = "new"
    /\ Move(u, IF handle = "open" THEN "resolved" ELSE "refused")
    /\ UNCHANGED <<handle, generation, refs, backing, thread, stopping>>

Acquire(u) ==
    /\ phase[u] = "resolved"
    /\ IF generation = 1 \/ Mutation = "StaleAcquire"
       THEN /\ Move(u, "reading")
            /\ refs' = IF Mutation = "UncountedRead" /\ \E v \in Users: phase[v] \in Readers
                       THEN refs ELSE refs + 1
       ELSE /\ Move(u, "refused") /\ UNCHANGED refs
    /\ UNCHANGED <<handle, generation, backing, thread, stopping>>

\* Each installed process can run the kernel entry stub immediately.
Install(u, p) ==
    /\ phase[u] = "reading" /\ Installed(u) = 1..(p - 1)
    /\ At(u, p, "testing") /\ backing' = backing + 1
    /\ UNCHANGED <<handle, generation, refs, phase, stopping>>

Finish(u) ==
    /\ phase[u] = "reading"
    /\ \/ /\ Installed(u) = Processes \/ (Mutation = "Partial" /\ Installed(u) # {})
          /\ Move(u, "waking")
       \/ /\ Installed(u) # Processes /\ Move(u, "aborting")
    /\ UNCHANGED <<handle, generation, refs, backing, thread, stopping>>

WakeList(u) ==
    thread' = [thread EXCEPT ![u] =
        [p \in Processes |-> IF thread[u][p] \in Linked THEN "testing" ELSE thread[u][p]]]

Wake(u) ==
    /\ phase[u] = "waking" /\ Move(u, "ready") /\ WakeList(u)
    /\ UNCHANGED <<handle, generation, refs, backing, stopping>>

Return(u) ==
    /\ phase[u] \in {"ready", "aborting"}
    /\ IF phase[u] = "ready"
       THEN /\ Move(u, "live") /\ UNCHANGED stopping
       ELSE /\ Move(u, "failed") /\ stopping' = stopping \cup {u}
    /\ DropReference
    /\ UNCHANGED <<handle, thread>>

Kill(u) ==
    /\ phase[u] = "live" /\ Move(u, "dying")
    /\ stopping' = stopping \cup {u}
    /\ UNCHANGED <<handle, generation, refs, backing, thread>>

Stop(u) ==
    /\ u \in stopping /\ WakeList(u)
    /\ stopping' = stopping \ {u}
    /\ UNCHANGED <<handle, generation, refs, backing, phase>>

Wait(u, p) ==
    /\ \/ /\ thread[u][p] = "testing" /\ phase[u] \notin Killed
          /\ At(u, p, IF phase[u] \in Released
                         \/ (Mutation = "FailedEntry" /\ phase[u] = "aborting")
                      THEN "user" ELSE "joining")
       \/ /\ thread[u][p] = "joining"
          /\ At(u, p, IF phase[u] \in Released /\ Mutation # "NoRecheck"
                      THEN "testing" ELSE "linked")
       \/ /\ thread[u][p] = "linked"
          /\ At(u, p, IF phase[u] \in Killed /\ Mutation # "MissedStop"
                      THEN "testing" ELSE "asleep")
    /\ UNCHANGED <<handle, generation, refs, backing, phase, stopping>>

Unmap(u, p) ==
    /\ thread[u][p] = "user" \/ (thread[u][p] = "testing" /\ phase[u] \in Killed)
    /\ At(u, p, "unmapped")
    /\ backing' = IF Mutation = "EarlyRelease" THEN backing - 1 ELSE backing
    /\ UNCHANGED <<handle, generation, refs, phase, stopping>>

Flush(u, p) ==
    /\ thread[u][p] = "unmapped" /\ At(u, p, "flushed")
    /\ backing' = IF Mutation = "EarlyRelease" THEN backing ELSE backing - 1
    /\ UNCHANGED <<handle, generation, refs, phase, stopping>>

Progress ==
    \/ ReleaseHandle
    \/ \E u \in Users:
        \/ Resolve(u) \/ Acquire(u) \/ Finish(u) \/ Wake(u) \/ Return(u) \/ Stop(u)
        \/ \E p \in Processes:
            \/ Install(u, p) \/ Wait(u, p) \/ Flush(u, p)
            \/ phase[u] \in Killed /\ Unmap(u, p)

Next ==
    \/ Progress \/ Close
    \/ \E u \in Users:
        \/ Kill(u)
        \/ phase[u] \notin Killed /\ \E p \in Processes: Unmap(u, p)

Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

ReadLifetime == \A u \in Users: phase[u] \in Readers => generation = 1
BackingLifetime == \A u \in Users: Reachable(u) # {} => backing > 0

Conservation ==
    /\ (IF generation = 1 THEN refs ELSE 0)
        = (IF handle = "closed" THEN 0 ELSE 1) + Cardinality({u \in Users: phase[u] \in Readers})
    /\ backing = (IF generation = 1 THEN 1 ELSE 0)
                 + Cardinality({<<u, p>> \in Users \X Processes: p \in Reachable(u)})

CompleteRestore == \A u \in Users: phase[u] \in Released => Installed(u) = Processes
EntryBarrier == \A u \in Users, p \in Processes:
    thread[u][p] = "user" => phase[u] \in Released /\ Installed(u) = Processes

NoLostWake == \A u \in Users, p \in Processes:
    thread[u][p] = "asleep" =>
        phase[u] \in {"reading", "aborting", "waking"} \/ u \in stopping

Settled(u) ==
    \/ phase[u] = "refused"
    \/ phase[u] \in Killed /\ Reachable(u) = {} /\ u \notin stopping
    \/ phase[u] = "live" /\ \A p \in Processes: thread[u][p] \in {"user", "flushed"}

Completion == <>[](handle # "closing" /\ \A u \in Users: Settled(u))
=============================================================================
