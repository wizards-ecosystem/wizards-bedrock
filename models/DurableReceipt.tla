------------------------- MODULE DurableReceipt -------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS FlushDataFirst, CheckIdentity
Batches == 1..3
Slots == 1..2
DataKeys == Batches \X (1..2)
Empty == 0
Torn == 4
Slot(b) == 1 + ((b - 1) % 2)

VARIABLES diskData, diskReceipt, cacheData, cacheReceipt, dirtyData,
          dirtyReceipt, phase, batch, acknowledged
vars == <<diskData, diskReceipt, cacheData, cacheReceipt, dirtyData,
          dirtyReceipt, phase, batch, acknowledged>>
Complete(b) == \A i \in 1..2: diskData[<<b, i>>] = b
CachedComplete(b) == \A i \in 1..2: cacheData[<<b, i>>] = b

Init ==
    /\ diskData = [k \in DataKeys |-> Empty]
    /\ diskReceipt = [s \in Slots |-> Empty]
    /\ cacheData = diskData /\ cacheReceipt = diskReceipt
    /\ dirtyData = {} /\ dirtyReceipt = {}
    /\ phase = "Idle" /\ batch = 1 /\ acknowledged = 0

Start ==
    /\ phase = "Idle" /\ batch \in Batches
    /\ phase' = "Data"
    /\ UNCHANGED <<diskData, diskReceipt, cacheData, cacheReceipt,
                   dirtyData, dirtyReceipt, batch, acknowledged>>

WriteData ==
    /\ phase = "Data"
    /\ cacheData' = [cacheData EXCEPT ![<<batch, 1>>] = batch]
    /\ dirtyData' = dirtyData \cup {<<batch, 1>>}
    /\ phase' = "DataSecond"
    /\ UNCHANGED <<diskData, diskReceipt, cacheReceipt, dirtyReceipt, batch, acknowledged>>

WriteSecond ==
    /\ phase = "DataSecond"
    /\ cacheData' = [cacheData EXCEPT ![<<batch, 2>>] = batch]
    /\ dirtyData' = dirtyData \cup {<<batch, 2>>}
    /\ phase' = "DataWritten"
    /\ UNCHANGED <<diskData, diskReceipt, cacheReceipt, dirtyReceipt, batch, acknowledged>>

FlushData ==
    /\ phase = "DataWritten"
    /\ diskData' = [k \in DataKeys |-> IF k \in dirtyData THEN cacheData[k] ELSE diskData[k]]
    /\ dirtyData' = {}
    /\ phase' = "DataFlushed"
    /\ UNCHANGED <<diskReceipt, cacheData, cacheReceipt, dirtyReceipt, batch, acknowledged>>

WriteReceipt ==
    /\ phase = "DataFlushed" \/ (~FlushDataFirst /\ phase = "DataWritten")
    /\ cacheReceipt' = [cacheReceipt EXCEPT ![Slot(batch)] = batch]
    /\ dirtyReceipt' = dirtyReceipt \cup {Slot(batch)}
    /\ phase' = "ReceiptWritten"
    /\ UNCHANGED <<diskData, diskReceipt, cacheData, dirtyData, batch, acknowledged>>

FlushReceipt ==
    /\ phase = "ReceiptWritten"
    /\ diskData' = [k \in DataKeys |-> IF k \in dirtyData THEN cacheData[k] ELSE diskData[k]]
    /\ diskReceipt' = [s \in Slots |-> IF s \in dirtyReceipt THEN cacheReceipt[s] ELSE diskReceipt[s]]
    /\ dirtyData' = {} /\ dirtyReceipt' = {}
    /\ phase' = "Ready"
    /\ UNCHANGED <<cacheData, cacheReceipt, batch, acknowledged>>

Ack ==
    /\ phase = "Ready"
    /\ acknowledged' = batch /\ batch' = batch + 1
    /\ phase' = "Idle"
    /\ UNCHANGED <<diskData, diskReceipt, cacheData, cacheReceipt, dirtyData, dirtyReceipt>>

\* An unflushed sector may reach the medium whole or torn, independently of other sectors.
PersistData(b, value) ==
    /\ b \in dirtyData /\ value \in {cacheData[b], Torn}
    /\ diskData' = [diskData EXCEPT ![b] = value]
    /\ UNCHANGED <<diskReceipt, cacheData, cacheReceipt, dirtyData, dirtyReceipt,
                   phase, batch, acknowledged>>
PersistReceipt(s, value) ==
    /\ s \in dirtyReceipt /\ value \in {cacheReceipt[s], Torn}
    /\ diskReceipt' = [diskReceipt EXCEPT ![s] = value]
    /\ UNCHANGED <<diskData, cacheData, cacheReceipt, dirtyData, dirtyReceipt,
                   phase, batch, acknowledged>>

Cut ==
    /\ phase # "Recover"
    /\ cacheData' = diskData /\ cacheReceipt' = diskReceipt
    /\ dirtyData' = {} /\ dirtyReceipt' = {}
    /\ phase' = "Recover"
    /\ UNCHANGED <<diskData, diskReceipt, batch, acknowledged>>

Restart ==
    /\ phase \notin {"Recover", "RecoverFlush"}
    /\ phase' = "Recover"
    /\ UNCHANGED <<diskData, diskReceipt, cacheData, cacheReceipt, dirtyData,
                   dirtyReceipt, batch, acknowledged>>

Recover ==
    /\ phase = "Recover"
    /\ IF batch \in Batches /\
          (IF CheckIdentity THEN cacheReceipt[Slot(batch)] = batch
                            ELSE cacheReceipt[Slot(batch)] \in Batches)
       THEN /\ phase' = IF CachedComplete(batch) THEN "RecoverFlush" ELSE "Failed"
       ELSE /\ phase' = "Idle"
    /\ UNCHANGED <<diskData, diskReceipt, cacheData, cacheReceipt, dirtyData,
                   dirtyReceipt, batch, acknowledged>>

RecoverFlush ==
    /\ phase = "RecoverFlush"
    /\ diskData' = [k \in DataKeys |-> IF k \in dirtyData THEN cacheData[k] ELSE diskData[k]]
    /\ diskReceipt' = [s \in Slots |-> IF s \in dirtyReceipt THEN cacheReceipt[s] ELSE diskReceipt[s]]
    /\ dirtyData' = {} /\ dirtyReceipt' = {}
    /\ phase' = "Ready"
    /\ UNCHANGED <<cacheData, cacheReceipt, batch, acknowledged>>

Next == Start \/ WriteData \/ WriteSecond \/ FlushData \/ WriteReceipt \/ FlushReceipt \/ Ack \/ Cut \/ Restart \/ Recover \/ RecoverFlush
        \/ (\E k \in DataKeys: \E v \in {k[1], Torn}: PersistData(k, v))
        \/ (\E s \in Slots: \E v \in Batches \cup {Torn}: PersistReceipt(s, v))
Spec == Init /\ [][Next]_vars

AcknowledgedSurvives == acknowledged = 0 \/
    /\ diskReceipt[Slot(acknowledged)] = acknowledged
    /\ Complete(acknowledged)
ReceiptHasOutcome == phase = "Recover" /\ batch \in Batches /\
    diskReceipt[Slot(batch)] = batch => Complete(batch)
ReadyHasOutcome == phase = "Ready" =>
    /\ diskReceipt[Slot(batch)] = batch
    /\ Complete(batch)
=============================================================================
