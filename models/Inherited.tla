---------------------------- MODULE Inherited ----------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "AliasRelease", "AliasDebit", "FailedCredit", "BeforeFlush",
                     "EarlyDrain"}

Children == 1..2
Assembling == {"paid", "building", "failed"}
Clearing == {"unmapping", "clearing", "failed"}
Local == {"building", "live"} \cup Clearing

VARIABLES parent, handle, staged, generation, refs, quota, phase, aliases, pending
vars == <<parent, handle, staged, generation, refs, quota, phase, aliases, pending>>

Init ==
    /\ parent = "live" /\ handle = TRUE /\ staged = TRUE
    /\ generation = 1 /\ refs = 2 /\ quota = 1
    /\ phase = [c \in Children |-> "new"]
    /\ aliases = [c \in Children |-> 0]
    /\ pending = [c \in Children |-> 0]

Move(c, state) == phase' = [phase EXCEPT ![c] = state]
Busy == \E c \in Children: phase[c] \in Assembling
Detached == \A c \in Children: phase[c] = "detached"
Count(p) == IF p THEN 1 ELSE 0

\* The handle and staged mapping are independent. Reuse the source slot at the last drop.
DropSource ==
    /\ refs > 0 /\ refs' = refs - 1
    /\ generation' = IF refs = 1 THEN 2 ELSE generation
    /\ quota' = quota - Count(refs = 1)

Close ==
    /\ handle /\ handle' = FALSE /\ DropSource
    /\ UNCHANGED <<parent, staged, phase, aliases, pending>>

ClearStage ==
    /\ staged /\ ~Busy /\ staged' = FALSE /\ DropSource
    /\ UNCHANGED <<parent, handle, phase, aliases, pending>>

\* One staged space supplies two aliases. The debit precedes the local object's construction.
Admit(c) ==
    /\ parent = "live" /\ staged /\ ~Busy /\ phase[c] = "new"
    /\ Move(c, "paid") /\ quota' = quota + 1
    /\ UNCHANGED <<parent, handle, staged, generation, refs, aliases, pending>>

Build(c) ==
    /\ phase[c] = "paid"
    /\ \/ /\ Move(c, "done") /\ quota' = quota - 1 /\ UNCHANGED <<refs, aliases>>
       \/ /\ Move(c, "building") /\ refs' = refs + 1
          /\ aliases' = [aliases EXCEPT ![c] = 2]
          /\ quota' = quota + Count(Mutation = "AliasDebit")
    /\ UNCHANGED <<parent, handle, staged, generation, pending>>

\* Both records exist before the first fill. A failed fill clears just the installed leaves.
Finish(c) ==
    /\ phase[c] = "building"
    /\ \/ /\ Move(c, "live") /\ UNCHANGED pending
       \/ /\ Move(c, "failed") /\ \E n \in 0..2: pending' = [pending EXCEPT ![c] = n]
    /\ UNCHANGED <<parent, handle, staged, generation, refs, quota, aliases>>

Unmap(c) ==
    /\ phase[c] = "live"
    /\ \/ /\ Move(c, "unmapping") /\ pending' = [pending EXCEPT ![c] = 1]
       \/ /\ Move(c, "clearing") /\ pending' = [pending EXCEPT ![c] = aliases[c]]
    /\ UNCHANGED <<parent, handle, staged, generation, refs, quota, aliases>>

Flush(c) ==
    /\ phase[c] \in Clearing /\ pending[c] > 0
    /\ pending' = [pending EXCEPT ![c] = @ - 1]
    /\ UNCHANGED <<parent, handle, staged, generation, refs, quota, phase, aliases>>

Release(c) ==
    /\ phase[c] \in Clearing
    /\ pending[c] = 0 \/ (Mutation = "BeforeFlush" /\ aliases[c] = 1)
    /\ aliases' = [aliases EXCEPT ![c] = @ - 1]
    /\ IF aliases[c] = 1
       THEN /\ Move(c, "credited") /\ UNCHANGED <<refs, generation>>
            /\ quota' = quota - Count(Mutation # "FailedCredit" \/ phase[c] # "failed")
       ELSE /\ Move(c, IF phase[c] = "unmapping" THEN "live" ELSE phase[c])
            /\ IF Mutation = "AliasRelease" /\ phase[c] = "unmapping"
               THEN DropSource ELSE UNCHANGED <<refs, generation, quota>>
    /\ UNCHANGED <<parent, handle, staged, pending>>

DropLocal(c) ==
    /\ phase[c] = "credited" /\ Move(c, "done") /\ DropSource
    /\ UNCHANGED <<parent, handle, staged, aliases, pending>>

Detach(c) ==
    /\ phase[c] = "done" \/ (phase[c] = "new" /\ parent = "dying")
    /\ Move(c, "detached")
    /\ UNCHANGED <<parent, handle, staged, generation, refs, quota, aliases, pending>>

Kill ==
    /\ parent = "live" /\ parent' = "dying"
    /\ UNCHANGED <<handle, staged, generation, refs, quota, phase, aliases, pending>>

Drain ==
    /\ parent = "dying" /\ ~staged /\ (Detached \/ Mutation = "EarlyDrain")
    /\ parent' = "drained" /\ handle' = FALSE
    /\ refs' = 0 /\ generation' = 2 /\ quota' = quota - Count(generation = 1)
    /\ UNCHANGED <<staged, phase, aliases, pending>>

Progress ==
    \/ parent = "dying" /\ ClearStage
    \/ Drain
    \/ \E c \in Children:
        \/ Build(c) \/ Finish(c) \/ Flush(c) \/ Release(c) \/ DropLocal(c) \/ Detach(c)
        \/ parent = "dying" /\ Unmap(c)

Next ==
    \/ Progress \/ Close \/ ClearStage \/ Kill
    \/ \E c \in Children: Admit(c) \/ Unmap(c)

Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

SourceLifetime ==
    \A c \in Children: aliases[c] > 0 \/ pending[c] > 0 => generation = 1

FlushBarrier == \A c \in Children: pending[c] > 0 => phase[c] \in Clearing
DrainBarrier == parent = "drained" => Detached

References ==
    /\ refs = Count(handle) + Count(staged)
              + Cardinality({c \in Children: aliases[c] > 0 \/ phase[c] = "credited"})
    /\ (generation = 1) = (refs > 0)

Charges ==
    quota = Count(generation = 1)
            + Cardinality({c \in Children: phase[c] = "paid" \/ phase[c] \in Local})

Completion ==
    <>[](\/ parent = "live" /\ \A c \in Children: phase[c] \in {"new", "live", "detached"}
         \/ parent = "drained" /\ Detached /\ refs = 0 /\ quota = 0)
=============================================================================
