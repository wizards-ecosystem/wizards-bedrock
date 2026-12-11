----------------------------- MODULE FileTurns -----------------------------
\* One world's FIFO. A pending slot can be reused between cancellation and
\* removal of the old work key. A device turn can yield once before finishing.
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS CheckId
Tickets == 1..3
Slots == 1..2
Depth == 2
Empty == 0

VARIABLES fifo, slot, pending, state, yielded, running, ready
vars == <<fifo, slot, pending, state, yielded, running, ready>>

Init ==
    /\ fifo = <<>>
    /\ slot = [t \in Tickets |-> Empty]
    /\ pending = [s \in Slots |-> Empty]
    /\ state = [t \in Tickets |-> "New"]
    /\ yielded = {}
    /\ running = Empty
    /\ ready = FALSE

Admit(t, s) ==
    /\ state[t] = "New" /\ pending[s] = Empty /\ Len(fifo) < Depth
    /\ slot' = [slot EXCEPT ![t] = s]
    /\ pending' = [pending EXCEPT ![s] = t]
    /\ state' = [state EXCEPT ![t] = "Queued"]
    /\ fifo' = Append(fifo, t)
    /\ ready' = TRUE
    /\ UNCHANGED <<yielded, running>>

Cancel(t) ==
    /\ state[t] = "Queued"
    /\ pending' = [pending EXCEPT ![slot[t]] = Empty]
    /\ state' = [state EXCEPT ![t] = "Removing"]
    /\ UNCHANGED <<slot, fifo, yielded, running, ready>>

Remove(t) ==
    /\ state[t] = "Removing"
    /\ fifo' = SelectSeq(fifo, LAMBDA item: item # t)
    /\ ready' = (Len(fifo') > 0)
    /\ state' = [state EXCEPT ![t] = "Done"]
    /\ UNCHANGED <<slot, pending, yielded, running>>

Claim ==
    /\ ready /\ running = Empty /\ Len(fifo) > 0
    /\ LET t == Head(fifo)
           owner == pending[slot[t]]
       IN /\ owner # Empty
          /\ ~CheckId \/ owner = t
          /\ running' = t
          /\ state' = [state EXCEPT ![t] = "Running"]
    /\ UNCHANGED <<fifo, slot, pending, yielded, ready>>

YieldTurn ==
    /\ running # Empty /\ running \notin yielded
    /\ yielded' = yielded \cup {running}
    /\ state' = [state EXCEPT ![running] = "Queued"]
    /\ running' = Empty
    /\ UNCHANGED <<slot, pending, fifo, ready>>

Finish ==
    /\ running # Empty
    /\ state' = [state EXCEPT ![running] = "Done"]
    /\ pending' = [pending EXCEPT ![slot[running]] = Empty]
    /\ fifo' = Tail(fifo)
    /\ ready' = (Len(fifo') > 0)
    /\ running' = Empty
    /\ UNCHANGED <<slot, yielded>>

Progress == Claim \/ YieldTurn \/ Finish \/ (\E t \in Tickets: Remove(t))
Next == Progress \/ (\E t \in Tickets: Cancel(t) \/ (\E s \in Slots: Admit(t, s)))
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

EveryRequestEnds == \A t \in Tickets: (state[t] # "New") ~> (state[t] = "Done")
=============================================================================
