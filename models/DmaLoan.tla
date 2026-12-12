----------------------------- MODULE DmaLoan -----------------------------
\* Two successive driver worlds, a sibling holding a transferred handle and
\* two mapper slots. The owner's own mapping survives both loans. A reserved
\* mapper can finish installing a translation after hardware retirement.
EXTENDS Naturals

CONSTANTS CheckTarget, WaitForMappers, WaitForFlush, RequireDrain
VARIABLES generation, device, slot, borrower, translations, uncertain
vars == <<generation, device, slot, borrower, translations, uncertain>>
Slots == 1..2
Worlds == 1..3
Init ==
    /\ generation = 0
    /\ device = "free"
    /\ slot = [i \in Slots |-> "free"]
    /\ borrower = [i \in Slots |-> 0]
    /\ translations = {}
    /\ uncertain = FALSE

Prepare ==
    /\ generation < 2 /\ device = "free"
    /\ ~WaitForMappers \/ (\A i \in Slots: slot[i] = "free")
    /\ generation' = generation + 1 /\ device' = "preparing"
    /\ UNCHANGED <<slot, borrower, translations, uncertain>>

Admit ==
    /\ device = "preparing" /\ device' = "active"
    /\ UNCHANGED <<generation, slot, borrower, translations, uncertain>>

Retire ==
    /\ device \in {"preparing", "active"}
    /\ uncertain' \in BOOLEAN
    /\ device' = IF uncertain' /\ RequireDrain THEN "retained" ELSE "free"
    /\ UNCHANGED <<generation, slot, borrower, translations>>

Reserve(i, w) ==
    /\ slot[i] = "free" /\ device = "active"
    /\ ~CheckTarget \/ w = generation
    /\ slot' = [slot EXCEPT ![i] = "reserved"]
    /\ borrower' = [borrower EXCEPT ![i] = w]
    /\ UNCHANGED <<generation, device, translations, uncertain>>

Install(i) ==
    /\ slot[i] = "reserved"
    /\ slot' = [slot EXCEPT ![i] = "mapped"]
    /\ translations' = translations \cup {<<i, borrower[i]>>}
    /\ UNCHANGED <<generation, device, borrower, uncertain>>

Unmap(i) ==
    /\ slot[i] = "mapped"
    /\ slot' = [slot EXCEPT ![i] = "detached"]
    /\ UNCHANGED <<generation, device, borrower, translations, uncertain>>

Flush(i) ==
    /\ slot[i] = "detached"
    /\ translations' = translations \ {<<i, borrower[i]>>}
    /\ UNCHANGED <<generation, device, slot, borrower, uncertain>>

Release(i) ==
    /\ slot[i] \in {"reserved", "detached"}
    /\ ~WaitForFlush \/ <<i, borrower[i]>> \notin translations
    /\ slot' = [slot EXCEPT ![i] = "free"]
    /\ borrower' = [borrower EXCEPT ![i] = 0]
    /\ UNCHANGED <<generation, device, translations, uncertain>>

Next ==
    \/ Prepare \/ Admit \/ Retire
    \/ \E i \in Slots:
        \/ \E w \in Worlds: Reserve(i, w)
        \/ Install(i) \/ Unmap(i) \/ Flush(i) \/ Release(i)

Spec == Init /\ [][Next]_vars
Exclusive ==
    device \in {"preparing", "active"} =>
        /\ \A i \in Slots: slot[i] # "free" => borrower[i] = generation
        /\ \A t \in translations: t[2] = generation
Quarantine == uncertain => device = "retained"
=============================================================================
