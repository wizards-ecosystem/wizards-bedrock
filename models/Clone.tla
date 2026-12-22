------------------------------ MODULE Clone ------------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "StaleAcquire", "UncountedRead", "EarlyRelease", "Partial",
                     "FailedEntry", "EarlyDispatch", "DoubleDispatch", "LostRetire", "RunAfterKill",
                     "EarlyMove", "UncheckedMove"}

Users == 1..2
Caller == 0
Processes == 1..2
Readers == {"reading", "aborting", "committed"}
Committed == {"committed", "live"}
Unstarted == {"pending", "issuing"}

VARIABLES handle, generation, refs, backing, phase, thread, killed, consumed, endpoint, wants
vars == <<handle, generation, refs, backing, phase, thread, killed, consumed, endpoint, wants>>

Init ==
    /\ handle = "open" /\ generation = 1 /\ refs = 1 /\ backing = 1
    /\ phase = [u \in Users |-> "new"]
    /\ thread = [u \in Users |-> [p \in Processes |-> "absent"]]
    /\ killed = {}
    /\ consumed = [u \in Users |-> [p \in Processes |-> 0]]
    /\ endpoint = {Caller} /\ wants \in {{1}, {1, 2}}

Move(u, state) == phase' = [phase EXCEPT ![u] = state]
At(u, p, state) == thread' = [thread EXCEPT ![u][p] = state]
Installed(u) == {p \in Processes: thread[u][p] # "absent"}
Reachable(u) == {p \in Installed(u): thread[u][p] # "flushed"}
Pending(u) == {p \in Processes: thread[u][p] \in Unstarted}
Consume(u, p) == consumed' = [consumed EXCEPT ![u][p] = @ + 1]

\* Reuse the slot immediately on the last release. Only generation one owns this backing.
DropReference ==
    /\ generation' = IF refs = 1 THEN 2 ELSE generation
    /\ refs' = IF refs = 1 THEN 1 ELSE refs - 1
    /\ backing' = IF refs = 1 /\ generation = 1 THEN backing - 1 ELSE backing

Close ==
    /\ handle = "open" /\ handle' = "closing"
    /\ UNCHANGED <<endpoint, wants, generation, refs, backing, phase, thread, killed, consumed>>

ReleaseHandle ==
    /\ handle = "closing" /\ handle' = "closed" /\ DropReference
    /\ UNCHANGED <<endpoint, wants, phase, thread, killed, consumed>>

Resolve(u) ==
    /\ phase[u] = "new"
    /\ Move(u, IF handle = "open" THEN "resolved" ELSE "refused")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, thread, killed, consumed>>

Acquire(u) ==
    /\ phase[u] = "resolved"
    /\ IF generation = 1 \/ Mutation = "StaleAcquire"
       THEN /\ Move(u, "reading")
            /\ refs' = IF Mutation = "UncountedRead" /\ \E v \in Users: phase[v] \in Readers
                       THEN refs ELSE refs + 1
       ELSE /\ Move(u, "refused") /\ UNCHANGED refs
    /\ UNCHANGED <<endpoint, wants, handle, generation, backing, thread, killed, consumed>>

\* The caller offers one endpoint to every clone that wants it. The first to commit takes it.
Give(u) == endpoint' = (endpoint \ {Caller}) \cup {u}

Prepare(u, p) ==
    /\ phase[u] = "reading" /\ Installed(u) = 1..(p - 1)
    /\ At(u, p, "pending") /\ backing' = backing + 1
    /\ IF Mutation = "EarlyMove" /\ u \in wants /\ Caller \in endpoint
       THEN Give(u) ELSE UNCHANGED endpoint
    /\ UNCHANGED <<wants, handle, generation, refs, phase, killed, consumed>>

Finish(u) ==
    /\ phase[u] = "reading"
    /\ \/ /\ Installed(u) = Processes \/ (Mutation = "Partial" /\ Installed(u) # {})
          /\ Move(u, "committed")
          /\ IF u \in wants /\ u \notin endpoint
             THEN (Caller \in endpoint \/ Mutation = "UncheckedMove") /\ Give(u)
             ELSE UNCHANGED endpoint
       \/ /\ Installed(u) # Processes \/ u \in wants
          /\ Move(u, "aborting") /\ UNCHANGED endpoint
    /\ UNCHANGED <<wants, handle, generation, refs, backing, thread, killed, consumed>>

\* Taking the token out of its slot and placing the thread on a run queue are separate.
Take(u, p) ==
    /\ phase[u] = "committed" \/ (Mutation = "EarlyDispatch" /\ phase[u] = "reading")
    /\ thread[u][p] = "pending" /\ Pending(u) \cap (1..(p - 1)) = {}
    /\ At(u, p, "issuing")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, killed, consumed>>

Dispatch(u, p) ==
    /\ thread[u][p] = "issuing" \/ (Mutation = "DoubleDispatch" /\ thread[u][p] = "queued")
    /\ Consume(u, p) /\ At(u, p, "queued")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, killed>>

Discard(u, p) ==
    /\ phase[u] = "aborting" /\ thread[u][p] = "pending"
    /\ Consume(u, p) /\ At(u, p, IF Mutation = "FailedEntry" THEN "queued" ELSE "retired")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, killed>>

Return(u) ==
    /\ phase[u] \in {"committed", "aborting"}
    /\ Pending(u) = {} \/ (Mutation = "LostRetire" /\ phase[u] = "aborting")
    /\ IF phase[u] = "committed"
       THEN /\ Move(u, "live") /\ UNCHANGED killed
       ELSE /\ Move(u, "failed") /\ killed' = killed \cup {u}
    /\ DropReference
    /\ UNCHANGED <<endpoint, wants, handle, thread, consumed>>

Kill(u) ==
    /\ phase[u] \in {"reading", "committed", "live"} /\ u \notin killed
    /\ killed' = killed \cup {u}
    /\ thread' = [thread EXCEPT ![u] =
        [p \in Processes |-> IF thread[u][p] = "user" THEN "stopping" ELSE thread[u][p]]]
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, consumed>>

Enter(u, p) ==
    /\ thread[u][p] = "queued"
    /\ At(u, p, IF u \in killed /\ Mutation # "RunAfterKill" THEN "retired" ELSE "user")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, killed, consumed>>

Retire(u, p) ==
    /\ thread[u][p] \in {"user", "stopping"} /\ At(u, p, "retired")
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, backing, phase, killed, consumed>>

Unmap(u, p) ==
    /\ thread[u][p] = "retired" /\ At(u, p, "unmapped")
    /\ backing' = IF Mutation = "EarlyRelease" THEN backing - 1 ELSE backing
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, phase, killed, consumed>>

Flush(u, p) ==
    /\ thread[u][p] = "unmapped" /\ At(u, p, "flushed")
    /\ backing' = IF Mutation = "EarlyRelease" THEN backing ELSE backing - 1
    /\ UNCHANGED <<endpoint, wants, handle, generation, refs, phase, killed, consumed>>

Progress ==
    \/ ReleaseHandle
    \/ \E u \in Users:
        \/ Resolve(u) \/ Acquire(u) \/ Finish(u) \/ Return(u)
        \/ \E p \in Processes:
            \/ Prepare(u, p) \/ Take(u, p) \/ Dispatch(u, p) \/ Discard(u, p)
            \/ Enter(u, p) \/ Unmap(u, p) \/ Flush(u, p)
            \/ u \in killed /\ Retire(u, p)

Next ==
    \/ Progress \/ Close
    \/ \E u \in Users:
        \/ Kill(u)
        \/ u \notin killed /\ \E p \in Processes: Retire(u, p)

Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

ReadLifetime == \A u \in Users: phase[u] \in Readers => generation = 1
BackingLifetime == \A u \in Users: Reachable(u) # {} => backing > 0

Conservation ==
    /\ (IF generation = 1 THEN refs ELSE 0)
        = (IF handle = "closed" THEN 0 ELSE 1) + Cardinality({u \in Users: phase[u] \in Readers})
    /\ backing = (IF generation = 1 THEN 1 ELSE 0)
                 + Cardinality({<<u, p>> \in Users \X Processes: p \in Reachable(u)})

CompleteRestore == \A u \in Users: phase[u] \in Committed => Installed(u) = Processes
DispatchBarrier == \A u \in Users, p \in Processes:
    thread[u][p] \in {"issuing", "queued"} => phase[u] \in Committed
EntryBarrier == \A u \in Users, p \in Processes:
    thread[u][p] = "user" => phase[u] \in Committed /\ Installed(u) = Processes /\ u \notin killed

ConsumedOnce == \A u \in Users:
    /\ phase[u] \in {"live", "failed"} => Pending(u) = {}
    /\ \A p \in Processes:
        consumed[u][p] = IF p \in (Installed(u) \ Pending(u)) THEN 1 ELSE 0

\* One side holds the endpoint, a refused clone never does, and no thread runs before the move.
Reconnect ==
    /\ Cardinality(endpoint) = 1
    /\ \A u \in Users:
        /\ u \in endpoint => phase[u] \in Committed
        /\ u \in wants /\ phase[u] \in Committed => u \in endpoint

Settled(u) ==
    \/ phase[u] = "refused"
    \/ phase[u] \in {"live", "failed"} /\ u \in killed /\ Reachable(u) = {}
    \/ phase[u] = "live" /\ u \notin killed
       /\ \A p \in Processes: thread[u][p] \in {"user", "flushed"}

Completion == <>[](handle # "closing" /\ \A u \in Users: Settled(u))
=============================================================================
