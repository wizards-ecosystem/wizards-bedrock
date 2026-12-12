--------------------------- MODULE ProcessExit ---------------------------
\* Two threads in one process. Either record can be borrowed as the reaper
\* returns its address-space binding. A sole observer can wait at any time.
EXTENDS Naturals, FiniteSets

CONSTANTS CountAfterRelease, RespectBorrows
Threads == 1..2
VARIABLES bound, held, records, remaining, free, published, waiter
vars == <<bound, held, records, remaining, free, published, waiter>>

Init ==
    /\ bound = Threads /\ held \in SUBSET Threads
    /\ records = Threads /\ remaining = Threads /\ free = 0
    /\ published = FALSE /\ waiter = "absent"

DropHold(i) ==
    /\ i \in held /\ held' = held \ {i}
    /\ UNCHANGED <<bound, records, remaining, free, published, waiter>>

Unbind(i) ==
    /\ i \in bound /\ bound' = bound \ {i}
    /\ remaining' = IF CountAfterRelease THEN remaining ELSE remaining \ {i}
    /\ UNCHANGED <<held, records, free, published, waiter>>

Release(i) ==
    /\ i \in records /\ i \notin bound
    /\ ~RespectBorrows \/ i \notin held
    /\ records' = records \ {i} /\ free' = free + 1
    /\ remaining' = IF CountAfterRelease THEN remaining \ {i} ELSE remaining
    /\ UNCHANGED <<bound, held, published, waiter>>

Publish ==
    /\ remaining = {} /\ ~published /\ published' = TRUE
    /\ waiter' = IF waiter = "pending" THEN "done" ELSE waiter
    /\ UNCHANGED <<bound, held, records, remaining, free>>

Wait ==
    /\ waiter = "absent"
    /\ waiter' = IF published THEN "done" ELSE "pending"
    /\ UNCHANGED <<bound, held, records, remaining, free, published>>

Next ==
    \/ \E i \in Threads: DropHold(i) \/ Unbind(i) \/ Release(i)
    \/ Publish \/ Wait

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

NoBorrowedReuse == held \subseteq records
Conservation == free + Cardinality(records) = Cardinality(Threads)
BudgetReturned == waiter = "done" => published /\ free = Cardinality(Threads)
\* The finite trace assumes external borrows eventually end.
ObserverCompletes == <>(waiter = "done")
=============================================================================
