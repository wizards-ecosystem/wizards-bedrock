------------------------------ MODULE IdleRoot ------------------------------
\* One user address space whose root an idle task keeps loaded after the thread it replaced.
\* Each processor runs one of the space's threads, its idle task or another kernel thread. A
\* switch runs with interrupts off, so no handler runs inside it, but another processor's reclaim
\* can. Once every thread's binding is released, a kernel thread reclaims the root: it queues a
\* request to every processor that publishes the root, and each handler returns a borrowed root
\* before it acknowledges.
EXTENDS Naturals, FiniteSets

CONSTANTS
    CpuCount,       \* Processors that may run the space's threads.
    ThreadCount,    \* Threads bound to the space.
    KeepsPublished, \* An idle task leaves the root it keeps published; FALSE is a mutation.
    LeavesFirst,    \* A switch off a borrowed root unloads it before unpublishing; FALSE is one.
    Returns         \* The reclaim waits for every borrower; FALSE is a mutation.

ASSUME CpuCount \in Nat \ {0, 1}
ASSUME ThreadCount \in Nat \ {0}
ASSUME KeepsPublished \in BOOLEAN
ASSUME LeavesFirst \in BOOLEAN
ASSUME Returns \in BOOLEAN

Cpus == 1..CpuCount
Threads == 1..ThreadCount
IdleTask == 0
KernelThread == ThreadCount + 1

VARIABLES
    state,      \* Each thread: "ready", "running", "dead" once off its processor, "released".
    task,       \* What each processor runs: a thread, its idle task or another kernel thread.
    root,       \* The root each processor has loaded: "user" or "kernel".
    published,  \* Processors that publish the user root as loaded.
    leaving,    \* Processors inside a switch from a borrowed root to a kernel thread.
    queued,     \* Processors asked to return a borrowed root.
    rpc,        \* The reclaim's program counter.
    reclaimer,  \* The processor the reclaim runs on, 0 before it starts.
    pending     \* Processors the reclaim still waits for.

vars == << state, task, root, published, leaving, queued, rpc, reclaimer, pending >>

Init ==
    /\ state = [t \in Threads |-> "ready"]
    /\ task = [c \in Cpus |-> KernelThread]
    /\ root = [c \in Cpus |-> "kernel"]
    /\ published = {}
    /\ leaving = {}
    /\ queued = {}
    /\ rpc = "idle"
    /\ reclaimer = 0
    /\ pending = {}

Waits(c) == rpc = "waiting" /\ c = reclaimer

\* A thread of the space is switched in: the root is published before it is loaded.
Run(c, t) ==
    /\ ~Waits(c)
    /\ c \notin leaving
    /\ task[c] \notin Threads
    /\ state[t] = "ready"
    /\ state' = [state EXCEPT ![t] = "running"]
    /\ task' = [task EXCEPT ![c] = t]
    /\ root' = [root EXCEPT ![c] = "user"]
    /\ published' = published \cup {c}
    /\ UNCHANGED << leaving, queued, rpc, reclaimer, pending >>

\* The idle task replaces a thread and keeps the root. The thread's binding outlives the switch.
Idle(c, dies) ==
    /\ ~Waits(c)
    /\ task[c] \in Threads
    /\ state' = [state EXCEPT ![task[c]] = IF dies THEN "dead" ELSE "ready"]
    /\ task' = [task EXCEPT ![c] = IdleTask]
    /\ published' = IF KeepsPublished THEN published ELSE published \ {c}
    /\ UNCHANGED << root, leaving, queued, rpc, reclaimer, pending >>

\* The idle task replaces a kernel thread, which had the kernel root loaded.
Rest(c) ==
    /\ ~Waits(c)
    /\ task[c] = KernelThread
    /\ task' = [task EXCEPT ![c] = IdleTask]
    /\ UNCHANGED << state, root, published, leaving, queued, rpc, reclaimer, pending >>

\* A kernel thread replaces one of the space's threads, whose binding outlives the switch.
Kernel(c, dies) ==
    /\ task[c] \in Threads
    /\ state' = [state EXCEPT ![task[c]] = IF dies THEN "dead" ELSE "ready"]
    /\ task' = [task EXCEPT ![c] = KernelThread]
    /\ root' = [root EXCEPT ![c] = "kernel"]
    /\ published' = published \ {c}
    /\ UNCHANGED << leaving, queued, rpc, reclaimer, pending >>

\* A kernel thread replaces the idle task: the first half of the switch.
Leave(c) ==
    /\ task[c] = IdleTask
    /\ c \notin leaving
    /\ leaving' = leaving \cup {c}
    /\ IF LeavesFirst
       THEN /\ root' = [root EXCEPT ![c] = "kernel"]
            /\ UNCHANGED published
       ELSE /\ published' = published \ {c}
            /\ UNCHANGED root
    /\ UNCHANGED << state, task, queued, rpc, reclaimer, pending >>

\* The second half: the kernel root is loaded and the publication cleared.
Arrive(c) ==
    /\ c \in leaving
    /\ leaving' = leaving \ {c}
    /\ task' = [task EXCEPT ![c] = KernelThread]
    /\ root' = [root EXCEPT ![c] = "kernel"]
    /\ published' = published \ {c}
    /\ UNCHANGED << state, queued, rpc, reclaimer, pending >>

\* A dead thread off every processor gives its binding back.
Release(t) ==
    /\ state[t] = "dead"
    /\ state' = [state EXCEPT ![t] = "released"]
    /\ UNCHANGED << task, root, published, leaving, queued, rpc, reclaimer, pending >>

\* With no binding left, only a borrower can still have the root loaded.
Begin(c) ==
    /\ rpc = "idle"
    /\ task[c] = KernelThread
    /\ \A t \in Threads: state[t] = "released"
    /\ reclaimer' = c
    /\ queued' = queued \cup published
    /\ pending' = IF Returns THEN published ELSE {}
    /\ rpc' = "waiting"
    /\ UNCHANGED << state, task, root, published, leaving >>

\* The handler never runs inside a switch: an idle task returns the root, any other has none.
Handle(d) ==
    /\ d \in queued
    /\ d \notin leaving
    /\ IF task[d] = IdleTask
       THEN /\ root' = [root EXCEPT ![d] = "kernel"]
            /\ published' = published \ {d}
       ELSE UNCHANGED << root, published >>
    /\ queued' = queued \ {d}
    /\ pending' = pending \ {d}
    /\ UNCHANGED << state, task, leaving, rpc, reclaimer >>

\* The root and its tables return to their pool.
Finish ==
    /\ rpc = "waiting"
    /\ pending = {}
    /\ rpc' = "done"
    /\ UNCHANGED << state, task, root, published, leaving, queued, reclaimer, pending >>

Next ==
    \/ \E c \in Cpus, t \in Threads: Run(c, t)
    \/ \E c \in Cpus, dies \in BOOLEAN: Idle(c, dies) \/ Kernel(c, dies)
    \/ \E c \in Cpus: Rest(c) \/ Leave(c) \/ Arrive(c)
    \/ \E t \in Threads: Release(t)
    \/ \E c \in Cpus: Begin(c) \/ Handle(c)
    \/ Finish

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ \A c \in Cpus: WF_vars(Arrive(c))
    \* A pending request is taken as soon as a switch ends, however often switches recur.
    /\ \A d \in Cpus: SF_vars(Handle(d))
    /\ WF_vars(Finish)

\* Shootdown: a root returns to its pool only after every processor has left it.
FreedOnlyWhenUnloaded == rpc = "done" => \A c \in Cpus: root[c] = "kernel"

\* Shootdown: a processor that has the root loaded publishes it, so every flush reaches it.
LoadedIsPublished == \A c \in Cpus: root[c] = "user" => c \in published

\* Only the space's own threads and an idle task run on its root.
KernelThreadsOnKernelRoot == \A c \in Cpus: task[c] = KernelThread => root[c] = "kernel"

\* Shootdown: no processor waits with interrupts off, so the reclaim ends.
ReclaimEnds == rpc = "waiting" ~> rpc = "done"

TypeOK ==
    /\ state \in [Threads -> {"ready", "running", "dead", "released"}]
    /\ task \in [Cpus -> 0..ThreadCount + 1]
    /\ root \in [Cpus -> {"user", "kernel"}]
    /\ published \subseteq Cpus
    /\ leaving \subseteq Cpus
    /\ queued \subseteq Cpus
    /\ rpc \in {"idle", "waiting", "done"}
    /\ reclaimer \in 0..CpuCount
    /\ pending \subseteq queued

=============================================================================
