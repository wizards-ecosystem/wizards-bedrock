----------------------------- MODULE FileTurns -----------------------------
\* One world's FIFO. A pending slot can be reused between cancellation and
\* removal of the old work key. A device turn can yield once before finishing.
EXTENDS Naturals, Sequences, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "StaleSlot", "StalePayer", "OwnerCharge"}
Tickets == 1..3
Slots == 1..2
Depth == 2
Empty == 0
QueueOwner == 1
Payers == {QueueOwner, 2}

VARIABLES fifo, slot, pending, state, yielded, running, indexed, selected,
          submitted, held, cancelled, charges
vars == <<fifo, slot, pending, state, yielded, running, indexed, selected,
          submitted, held, cancelled, charges>>
ready == indexed # Empty

Init ==
    /\ fifo = <<>>
    /\ slot = [t \in Tickets |-> Empty]
    /\ pending = [s \in Slots |-> Empty]
    /\ state = [t \in Tickets |-> "New"]
    /\ yielded = {}
    /\ running = Empty
    /\ indexed = Empty /\ selected = Empty
    /\ submitted = [t \in Tickets |-> Empty]
    /\ held = [t \in Tickets |-> Empty]
    /\ cancelled = {}
    /\ charges = [t \in Tickets |-> <<>>]

Admit(t, s, payer) ==
    /\ state[t] = "New" /\ pending[s] = Empty /\ Len(fifo) < Depth
    /\ slot' = [slot EXCEPT ![t] = s]
    /\ pending' = [pending EXCEPT ![s] = t]
    /\ state' = [state EXCEPT ![t] = "Queued"]
    /\ fifo' = Append(fifo, t)
    /\ submitted' = [submitted EXCEPT ![t] = payer]
    /\ held' = [held EXCEPT ![t] = payer]
    /\ indexed' = IF ready THEN indexed ELSE payer
    /\ UNCHANGED <<yielded, running, selected, cancelled, charges>>

Cancel(t) ==
    /\ state[t] = "Queued"
    /\ pending' = [pending EXCEPT ![slot[t]] = Empty]
    /\ state' = [state EXCEPT ![t] = "Removing"]
    /\ cancelled' = cancelled \cup {t}
    /\ UNCHANGED <<slot, fifo, yielded, running, indexed, selected, submitted, held, charges>>

Release(t) ==
    /\ held' = [held EXCEPT ![t] = Empty]
    /\ indexed' = IF Len(fifo') = 0 THEN Empty ELSE held'[Head(fifo')]

Remove(t) ==
    /\ state[t] = "Removing"
    /\ fifo' = SelectSeq(fifo, LAMBDA item: item # t)
    /\ Release(t)
    /\ state' = [state EXCEPT ![t] = "Done"]
    /\ UNCHANGED <<slot, pending, yielded, running, selected, submitted, cancelled, charges>>

Select ==
    /\ ready /\ running = Empty /\ selected = Empty
    /\ selected' = indexed
    /\ UNCHANGED <<fifo, slot, pending, state, yielded, running, indexed,
                   submitted, held, cancelled, charges>>

Retry ==
    /\ running = Empty /\ selected # Empty /\ selected # indexed
    /\ selected' = Empty
    /\ UNCHANGED <<fifo, slot, pending, state, yielded, running, indexed,
                   submitted, held, cancelled, charges>>

Claim ==
    /\ selected # Empty /\ running = Empty /\ Len(fifo) > 0
    /\ LET t == Head(fifo)
           ticket == pending[slot[t]]
       IN /\ ticket # Empty
          /\ Mutation = "StaleSlot" \/ ticket = t
          /\ Mutation = "StalePayer" \/ selected = held[t]
          /\ running' = t
          /\ state' = [state EXCEPT ![t] = "Running"]
    /\ UNCHANGED <<fifo, slot, pending, yielded, indexed, selected, submitted, held,
                   cancelled, charges>>

Charge ==
    /\ charges' = [charges EXCEPT ![running] =
        Append(@, IF Mutation = "OwnerCharge" THEN QueueOwner ELSE held[running])]
    /\ selected' = Empty
    /\ running' = Empty

YieldTurn ==
    /\ running # Empty /\ running \notin yielded
    /\ yielded' = yielded \cup {running}
    /\ state' = [state EXCEPT ![running] = "Queued"]
    /\ Charge
    /\ UNCHANGED <<slot, pending, fifo, indexed, submitted, held, cancelled>>

Finish ==
    /\ running # Empty
    /\ state' = [state EXCEPT ![running] = "Done"]
    /\ pending' = [pending EXCEPT ![slot[running]] = Empty]
    /\ fifo' = Tail(fifo)
    /\ Charge
    /\ Release(running)
    /\ UNCHANGED <<slot, yielded, submitted, cancelled>>

Progress == Select \/ Retry \/ Claim \/ YieldTurn \/ Finish \/ (\E t \in Tickets: Remove(t))
Next == Progress \/ (\E t \in Tickets: Cancel(t) \/ (\E s \in Slots, p \in Payers: Admit(t, s, p)))
Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

RunningOwnsRequest ==
    running # Empty => running = Head(fifo) /\ pending[slot[running]] = running

InFifo == {fifo[i] : i \in 1..Len(fifo)}
Conservation ==
    /\ Len(fifo) <= Depth /\ ready = (Len(fifo) > 0)
    /\ Cardinality(InFifo) = Len(fifo)
    /\ InFifo = {t \in Tickets: state[t] \in {"Queued", "Running", "Removing"}}
    /\ \A s \in Slots: pending[s] # Empty =>
        (slot[pending[s]] = s /\ state[pending[s]] \in {"Queued", "Running"})
    /\ \A t \in Tickets: state[t] \in {"Queued", "Running"} => pending[slot[t]] = t

PayerHeld ==
    /\ \A t \in Tickets: held[t] = IF t \in InFifo THEN submitted[t] ELSE Empty
    /\ ready => indexed = held[Head(fifo)]

SelectedPayer == running # Empty => selected = submitted[running]

ChargedToSubmitter ==
    \A t \in Tickets:
        /\ Len(charges[t]) = (IF t \in yielded THEN 1 ELSE 0)
            + (IF state[t] = "Done" /\ t \notin cancelled THEN 1 ELSE 0)
        /\ \A i \in 1..Len(charges[t]): charges[t][i] = submitted[t]

EveryRequestEnds == \A t \in Tickets: (state[t] # "New") ~> (state[t] = "Done")
=============================================================================
