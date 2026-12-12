----------------------------- MODULE ServiceLoan -----------------------------
\* A three-hop delivered synchronous call: root, intermediate and immediate.
\* `Sample` abstracts one `Donation::delivered` check at dispatch or charge; it
\* does not model the elapsed interval between samples or atomic multi-CPU time.
\* `generation` and `live` abstract call cells, while `named` is the loan's
\* recorded chain. Reuse stands for consuming a cancelled cell and committing a
\* new call. A dying payer cannot grant a new sample.
EXTENDS Naturals, FiniteSets

CONSTANT CheckAncestor
ASSUME CheckAncestor \in BOOLEAN

Hops == 1..3
Generations == 1..2

VARIABLES generation, live, named, attached, payerLive, invalidCharge
vars == <<generation, live, named, attached, payerLive, invalidCharge>>

Init ==
    /\ generation = [i \in Hops |-> 1]
    /\ live = Hops
    /\ named = [i \in Hops |-> 1]
    /\ attached = FALSE
    /\ payerLive = TRUE
    /\ invalidCharge = FALSE

Valid(i) == i \in live /\ generation[i] = named[i]
AllValid == \A i \in Hops: Valid(i)
Checked == Valid(1) /\ Valid(3) /\ (CheckAncestor => Valid(2))

\* Receiving the call captures the delivered chain and its generations.
Attach ==
    /\ ~attached /\ payerLive /\ live = Hops
    /\ named' = generation
    /\ attached' = TRUE
    /\ UNCHANGED <<generation, live, payerLive, invalidCharge>>

\* Cancel or timeout ends a delivered call. Reuse changes its cell generation.
Cancel(i) ==
    /\ i \in live
    /\ live' = live \ {i}
    /\ UNCHANGED <<generation, named, attached, payerLive, invalidCharge>>

Reuse(i) ==
    /\ i \notin live /\ generation[i] = 1
    /\ generation' = [generation EXCEPT ![i] = 2]
    /\ live' = live \cup {i}
    /\ UNCHANGED <<named, attached, payerLive, invalidCharge>>

Detach ==
    /\ attached
    /\ attached' = FALSE
    /\ UNCHANGED <<generation, live, named, payerLive, invalidCharge>>

PayerDies ==
    /\ payerLive
    /\ payerLive' = FALSE
    /\ UNCHANGED <<generation, live, named, attached, invalidCharge>>

\* A charge is permitted on the sampled chain, not on a stale intermediate.
Sample ==
    /\ attached /\ payerLive /\ Checked
    /\ invalidCharge' = (invalidCharge \/ ~AllValid)
    /\ UNCHANGED <<generation, live, named, attached, payerLive>>

Next ==
    \/ Attach \/ Detach \/ PayerDies \/ Sample
    \/ \E i \in Hops: Cancel(i) \/ Reuse(i)

Spec == Init /\ [][Next]_vars
NoInvalidBilling == ~invalidCharge
TypeOK ==
    /\ generation \in [Hops -> Generations]
    /\ named \in [Hops -> Generations]
    /\ live \subseteq Hops
    /\ attached \in BOOLEAN /\ payerLive \in BOOLEAN /\ invalidCharge \in BOOLEAN
=============================================================================
