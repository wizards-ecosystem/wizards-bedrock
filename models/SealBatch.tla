------------------------------ MODULE SealBatch ------------------------------
EXTENDS Naturals

CONSTANT Mutation
ASSUME Mutation \in {"none", "ShortLocal", "MissedCpu", "IssueFirst", "NewestAck",
                     "OldestWait"}

Peers == 1..2
Pages == 4
Batch == 2

\* A prefix counts pages whose last writable translation has gone. Every peer
\* may have loaded every still-writable leaf, including between two requests.
VARIABLES phase, written, local, cleared, scanned, mailbox, issued, sampled, seen
vars == <<phase, written, local, cleared, scanned, mailbox, issued, sampled, seen>>

Init ==
    /\ phase = "write" /\ written = 0 /\ local = 0
    /\ cleared = [c \in Peers |-> 0]
    /\ scanned = {} /\ mailbox = {} /\ issued = 0
    /\ sampled = [c \in Peers |-> 0] /\ seen = [c \in Peers |-> 0]

Rewrite ==
    /\ phase = "write" /\ written < Pages
    /\ written' = written + 1
    /\ phase' = IF written' % Batch = 0 THEN "local" ELSE "write"
    /\ UNCHANGED <<local, cleared, scanned, mailbox, issued, sampled, seen>>

Invalidate ==
    /\ phase = "local"
    /\ local' = IF Mutation = "ShortLocal" THEN written - 1 ELSE written
    /\ phase' = "queue"
    /\ issued' = IF Mutation = "IssueFirst" THEN issued + 1 ELSE issued
    /\ UNCHANGED <<written, cleared, scanned, mailbox, sampled, seen>>

Queue(c) ==
    /\ phase = "queue" /\ c \notin scanned
    /\ scanned' = scanned \cup {c}
    /\ mailbox' = IF Mutation = "MissedCpu" /\ c = 2 THEN mailbox ELSE mailbox \cup {c}
    /\ UNCHANGED <<phase, written, local, cleared, issued, sampled, seen>>

Publish ==
    /\ phase = "queue" /\ scanned = Peers
    /\ issued' = IF Mutation = "IssueFirst" THEN issued ELSE issued + 1
    /\ scanned' = {}
    /\ phase' = IF written = Pages THEN "waiting" ELSE "write"
    /\ UNCHANGED <<written, local, cleared, mailbox, sampled, seen>>

\* The handler samples the generation before it exchanges the invalidation mask.
Drain(c) ==
    /\ sampled[c] = seen[c] /\ seen[c] < issued
    /\ sampled' = [sampled EXCEPT ![c] = issued]
    /\ cleared' = [cleared EXCEPT ![c] = IF c \in mailbox THEN written ELSE @]
    /\ mailbox' = mailbox \ {c}
    /\ UNCHANGED <<phase, written, local, scanned, issued, seen>>

Acknowledge(c) ==
    /\ sampled[c] > seen[c]
    /\ LET ack == IF Mutation = "NewestAck" THEN issued ELSE sampled[c]
       IN /\ seen' = [seen EXCEPT ![c] = ack]
          /\ sampled' = [sampled EXCEPT ![c] = ack]
    /\ UNCHANGED <<phase, written, local, cleared, scanned, mailbox, issued>>

Finish ==
    /\ phase = "waiting"
    /\ \A c \in Peers: seen[c] >= (IF Mutation = "OldestWait" THEN 1 ELSE issued)
    /\ phase' = "sealed"
    /\ UNCHANGED <<written, local, cleared, scanned, mailbox, issued, sampled, seen>>

Advance == Rewrite \/ Invalidate \/ (\E c \in Peers: Queue(c)) \/ Publish \/ Finish
Reply(c) == Drain(c) \/ Acknowledge(c)
Next == Advance \/ (\E c \in Peers: Reply(c))

Spec ==
    /\ Init /\ [][Next]_vars
    /\ WF_vars(Advance) /\ \A c \in Peers: WF_vars(Reply(c))

ReadOnly == phase = "sealed" => local = Pages /\ \A c \in Peers: cleared[c] = Pages
Completion == <>(phase = "sealed")

=============================================================================
