----------------------------- MODULE PcidShootdown -----------------------------
EXTENDS Naturals

CONSTANT DrainInactive

Cpus == 1..2
Spaces == 1..2

VARIABLES owner, active, installing, cached, mailbox, phase, scanned, targets,
          generation, requested, seen

vars == <<owner, active, installing, cached, mailbox, phase, scanned, targets,
          generation, requested, seen>>

Init ==
    /\ owner = [c \in Cpus |-> 0]
    /\ active = {}
    /\ installing = {}
    /\ cached = [c \in Cpus |-> {}]
    /\ mailbox = {}
    /\ phase = [s \in Spaces |-> "mapped"]
    /\ scanned = [s \in Spaces |-> {}]
    /\ targets = [s \in Spaces |-> {}]
    /\ generation = 0
    /\ requested = [s \in Spaces |-> 0]
    /\ seen = [c \in Cpus |-> 0]

Publish(c, s) ==
    /\ c \notin active \cup installing
    /\ owner[c] # s
    /\ owner' = [owner EXCEPT ![c] = s]
    /\ installing' = installing \cup {c}
    /\ UNCHANGED <<active, cached, mailbox, phase, scanned, targets, generation, requested, seen>>

Load(c) ==
    /\ c \in installing
    /\ cached' = [cached EXCEPT ![c] = {}]
    /\ installing' = installing \ {c}
    /\ active' = active \cup {c}
    /\ UNCHANGED <<owner, mailbox, phase, scanned, targets, generation, requested, seen>>

Resume(c) ==
    /\ c \notin active \cup installing
    /\ owner[c] # 0
    /\ active' = active \cup {c}
    /\ UNCHANGED <<owner, installing, cached, mailbox, phase, scanned, targets,
                   generation, requested, seen>>

SwitchOut(c) ==
    /\ c \in active
    /\ active' = active \ {c}
    /\ UNCHANGED <<owner, installing, cached, mailbox, phase, scanned, targets,
                   generation, requested, seen>>

Fill(c) ==
    /\ c \in active
    /\ phase[owner[c]] = "mapped"
    /\ owner[c] \notin cached[c]
    /\ cached' = [cached EXCEPT ![c] = {owner[c]}]
    /\ UNCHANGED <<owner, active, installing, mailbox, phase, scanned, targets,
                   generation, requested, seen>>

Clear(s) ==
    /\ phase[s] = "mapped"
    /\ phase' = [phase EXCEPT ![s] = "cleared"]
    /\ UNCHANGED <<owner, active, installing, cached, mailbox, scanned, targets,
                   generation, requested, seen>>

Scan(s, c) ==
    /\ phase[s] = "cleared"
    /\ c \notin scanned[s]
    /\ scanned' = [scanned EXCEPT ![s] = @ \cup {c}]
    /\ IF owner[c] = s /\ (DrainInactive \/ c \in active)
       THEN /\ targets' = [targets EXCEPT ![s] = @ \cup {c}]
            /\ mailbox' = mailbox \cup {c}
       ELSE UNCHANGED <<targets, mailbox>>
    /\ UNCHANGED <<owner, active, installing, cached, phase, generation, requested, seen>>

Issue(s) ==
    /\ phase[s] = "cleared"
    /\ scanned[s] = Cpus
    /\ phase' = [phase EXCEPT ![s] = "issued"]
    /\ generation' = generation + 1
    /\ requested' = [requested EXCEPT ![s] = generation']
    /\ UNCHANGED <<owner, active, installing, cached, mailbox, scanned, targets, seen>>

Answer(c) ==
    /\ c \notin installing
    /\ seen[c] < generation
    /\ cached' = [cached EXCEPT ![c] = IF c \in mailbox THEN {} ELSE @]
    /\ mailbox' = mailbox \ {c}
    /\ seen' = [seen EXCEPT ![c] = generation]
    /\ UNCHANGED <<owner, active, installing, phase, scanned, targets, generation, requested>>

Release(s) ==
    /\ phase[s] = "issued"
    /\ \A c \in targets[s]: seen[c] >= requested[s]
    /\ phase' = [phase EXCEPT ![s] = "freed"]
    /\ UNCHANGED <<owner, active, installing, cached, mailbox, scanned, targets,
                   generation, requested, seen>>

Next ==
    \/ \E c \in Cpus: Load(c) \/ Resume(c) \/ SwitchOut(c) \/ Fill(c) \/ Answer(c)
    \/ \E s \in Spaces: Clear(s) \/ Issue(s) \/ Release(s)
    \/ \E c \in Cpus, s \in Spaces: Publish(c, s) \/ Scan(s, c)

Spec ==
    /\ Init /\ [][Next]_vars
    /\ \A c \in Cpus: WF_vars(Load(c)) /\ SF_vars(Answer(c))
    /\ \A s \in Spaces: WF_vars(Release(s))

FreedOnlyWhenInvalidated ==
    \A c \in Cpus: \A s \in cached[c]:
        phase[s] = "freed" => c \in installing /\ owner[c] # s

TagsBelongToOwner ==
    \A c \in Cpus \ installing: cached[c] \subseteq {owner[c]}

FlushesComplete ==
    \A s \in Spaces: (phase[s] = "issued") ~> (phase[s] = "freed")

================================================================================
