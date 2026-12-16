--------------------------- MODULE MappingGate ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Mutation
ASSUME Mutation \in {"none", "IgnorePending", "LeakedWriter", "EarlySnapshot"}

Readers == 1..2
Writers == 1..2
Snapshot == 1

VARIABLES reader, writer, waiting, enteredWithWriter
vars == <<reader, writer, waiting, enteredWithWriter>>

HeldReaders == {r \in Readers: reader[r] = "holding"}
PendingWriters == {w \in Writers: writer[w] = "pending"}
ExclusiveWriters == {w \in Writers: writer[w] = "exclusive"}

Init ==
    /\ reader = [r \in Readers |-> "new"]
    /\ writer = [w \in Writers |-> "new"]
    /\ waiting = 0
    /\ enteredWithWriter = [r \in Readers |-> FALSE]

RequestRead(r) ==
    /\ reader[r] = "new"
    /\ reader' = [reader EXCEPT ![r] = "waiting"]
    /\ UNCHANGED <<writer, waiting, enteredWithWriter>>

AcquireRead(r) ==
    /\ reader[r] = "waiting"
    /\ ExclusiveWriters = {}
    /\ waiting = 0 \/ Mutation = "IgnorePending"
    /\ reader' = [reader EXCEPT ![r] = "holding"]
    /\ enteredWithWriter' = [enteredWithWriter EXCEPT ![r] = waiting # 0]
    /\ UNCHANGED <<writer, waiting>>

ReleaseRead(r) ==
    /\ reader[r] = "holding"
    /\ reader' = [reader EXCEPT ![r] = "done"]
    /\ UNCHANGED <<writer, waiting, enteredWithWriter>>

CancelRead(r) ==
    /\ reader[r] = "waiting"
    /\ reader' = [reader EXCEPT ![r] = "done"]
    /\ UNCHANGED <<writer, waiting, enteredWithWriter>>

RequestWrite(w) ==
    /\ writer[w] = "new"
    /\ writer' = [writer EXCEPT ![w] = "pending"]
    /\ waiting' = waiting + 1
    /\ UNCHANGED <<reader, enteredWithWriter>>

AcquireWrite(w) ==
    /\ writer[w] = "pending"
    /\ ExclusiveWriters = {}
    /\ HeldReaders = {} \/ (Mutation = "EarlySnapshot" /\ w = Snapshot)
    /\ writer' = [writer EXCEPT ![w] = "exclusive"]
    /\ waiting' = waiting - 1
    /\ UNCHANGED <<reader, enteredWithWriter>>

ReleaseWrite(w) ==
    /\ writer[w] = "exclusive"
    /\ writer' = [writer EXCEPT ![w] = "done"]
    /\ UNCHANGED <<reader, waiting, enteredWithWriter>>

CancelWrite(w) ==
    /\ writer[w] = "pending"
    /\ writer' = [writer EXCEPT ![w] = "cancelled"]
    /\ waiting' = IF Mutation = "LeakedWriter" THEN waiting ELSE waiting - 1
    /\ UNCHANGED <<reader, enteredWithWriter>>

Next ==
    \/ \E r \in Readers:
        \/ RequestRead(r) \/ AcquireRead(r) \/ ReleaseRead(r) \/ CancelRead(r)
    \/ \E w \in Writers:
        \/ RequestWrite(w) \/ AcquireWrite(w) \/ ReleaseWrite(w) \/ CancelWrite(w)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ reader \in [Readers -> {"new", "waiting", "holding", "done"}]
    /\ writer \in [Writers -> {"new", "pending", "exclusive", "done", "cancelled"}]
    /\ waiting \in 0..Cardinality(Writers)
    /\ enteredWithWriter \in [Readers -> BOOLEAN]

WaitingMatchesPending == waiting = Cardinality(PendingWriters)
WriterPriority == \A r \in Readers: reader[r] = "holding" => ~enteredWithWriter[r]
ExclusiveIsolation == ExclusiveWriters # {} => HeldReaders = {}
OneExclusiveWriter == Cardinality(ExclusiveWriters) <= 1
SnapshotExclusive == writer[Snapshot] = "exclusive" =>
    /\ HeldReaders = {}
    /\ ExclusiveWriters = {Snapshot}
=============================================================================
