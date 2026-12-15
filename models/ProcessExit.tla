--------------------------- MODULE ProcessExit ---------------------------
\* Two threads in one process. Either record can be borrowed as the reaper
\* returns its address-space binding. A sole observer can wait at any time.
EXTENDS Naturals, FiniteSets

CONSTANTS CountAfterRelease, RespectBorrows, RespectKill
Threads == 1..2
VARIABLES bound, held, records, remaining, free, published, waiter, kill, exited
vars == <<bound, held, records, remaining, free, published, waiter, kill, exited>>

Init ==
    /\ bound = Threads /\ held \in SUBSET Threads
    /\ records = Threads /\ remaining = Threads /\ free = 0
    /\ published = FALSE /\ waiter = "absent"
    /\ kill = "none" /\ exited = FALSE

Kill ==
    /\ kill = "none"
    /\ kill' = IF records = {} THEN "after" ELSE "before"
    /\ UNCHANGED <<bound, held, records, remaining, free, published, waiter, exited>>

DropHold(i) ==
    /\ i \in held /\ held' = held \ {i}
    /\ UNCHANGED <<bound, records, remaining, free, published, waiter, kill, exited>>

Depart(i) ==
    /\ remaining' = remaining \ {i}
    /\ exited' = (remaining = {i} /\ (kill = "none" \/ ~RespectKill))

Unbind(i) ==
    /\ i \in bound /\ bound' = bound \ {i}
    /\ IF CountAfterRelease THEN UNCHANGED <<remaining, exited>> ELSE Depart(i)
    /\ UNCHANGED <<held, records, free, published, waiter, kill>>

Release(i) ==
    /\ i \in records /\ i \notin bound
    /\ ~RespectBorrows \/ i \notin held
    /\ records' = records \ {i} /\ free' = free + 1
    /\ IF CountAfterRelease THEN Depart(i) ELSE UNCHANGED <<remaining, exited>>
    /\ UNCHANGED <<bound, held, published, waiter, kill>>

Publish ==
    /\ remaining = {} /\ ~published /\ published' = TRUE
    /\ waiter' = IF waiter = "pending" THEN "done" ELSE waiter
    /\ UNCHANGED <<bound, held, records, remaining, free, kill, exited>>

Wait ==
    /\ waiter = "absent"
    /\ waiter' = IF published THEN "done" ELSE "pending"
    /\ UNCHANGED <<bound, held, records, remaining, free, published, kill, exited>>

Next ==
    \/ \E i \in Threads: DropHold(i) \/ Unbind(i) \/ Release(i)
    \/ Kill \/ Publish \/ Wait

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

NoBorrowedReuse == held \subseteq records
Conservation == free + Cardinality(records) = Cardinality(Threads)
BudgetReturned == waiter = "done" => published /\ free = Cardinality(Threads)
FirstEnding == published => (exited <=> kill # "before")
\* The finite trace assumes external borrows eventually end.
ObserverCompletes == <>(waiter = "done")
=============================================================================
