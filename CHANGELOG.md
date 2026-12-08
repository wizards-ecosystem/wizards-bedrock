# Changelog

## 0.5.0

Programs run many threads, call each other synchronously, share memory across worlds and spawn
programs of their own, and every ring 0 interrupt runs on its own stack. Phase 7 is still open, so
no milestone closes with this release.

### Interrupts

- Every ring 0 trap phase except NMI, double fault and machine check runs on a guarded 32 KiB
  interrupt stack per processor. The scheduling decision is made there, and the thread switch runs
  afterwards on the interrupted thread's stack within a checked bound of 1 KiB (D-749).

### Threads and calls

- A program starts threads of its own, each charged to its world's threads limit, and a process ends
  with its last thread.
- Threads call, receive and reply synchronously: a caller hands its processor to a waiting server
  and pays for the server's time while the call is served, and every call still ends once under
  deadlines and kills (D-750 to D-758).
- A program registers shareable objects as buffers 1 to 15, so messages and replies land outside the
  data page.
- A ring's waker in another world wakes one waiter, which wakes the rest in its own context, so one
  world never pays for another's thread count (D-766).

### Channels

- A write follows every move of its peer and answers BUSY after five records, so a live peer is
  never refused as closed and a peer bounced between worlds cannot stretch one write (D-759).

### Memory

- A shareable memory object moves to another world as a weak name and maps there through a mapper
  slot its creator prepaid. Its owner takes every such mapping down before its frames go, and a
  world's kill waits for at most the mapper's current operation (D-760 to D-765).

### Spawn

- Programs build address spaces (`SpaceCreate`, `Reserve`, executable `Map` against a code quota),
  spawn processes into their own world or a descendant with `ProcessSpawn`, and observe them with
  `Wait` (D-767 to D-775). The kernel still starts its programs with its own ELF loader; the ring 3
  loader that replaces it comes next.

### Libraries

- `libs/order-tree`: an intrusive augmented AVL tree written for Verus, for the ordered run queue and
  sleepers that come next. Its proof and its test have not been run yet.

## 0.4.0

Bedrock runs programs in worlds it can hold whole, on every processor it admits, and states and
proves what its core pieces must keep true. Phase 7 is still open, so no milestone closes with this
release.

### Worlds

- Child worlds are created with donated arenas, their own keys and limits, inspected, and killed
  through a bounded teardown that credits every frame back.
- The kernel spawns a program into a child world with a given birth endpoint. A spawned program's
  observation lives in and is paid by the spawner's world.
- A child is published only while every ancestor lives, and a dying world's kill costs what the
  world holds, never a scan of the machine.
- Each world serves its own clock page, precision and random stream, and only a world granted raw
  time reads the counter directly.

### Threads and processors

- Threads are objects of their world, with records and kernel stacks in its arena. The fixed task
  table, save areas and stack arena are gone.
- Every admitted processor schedules from its own queue and idle thread, with wake placement, a
  reschedule vector and idle stealing. The release self-test and the shipped boot run on two
  processors.

### Channels and calls

- Channels carry bytes and moved handles between endpoints whose inboxes their holders prepaid. A
  refused write leaves every handle where it was.
- An endpoint moved across worlds is re-homed into its reader's world at the reader's cost, so two
  programs in sibling worlds talk, and a dead world's endpoints arrive dead.
- A ring call is answered once by a single-use reply right, and every call ends in exactly one of
  reply, abandoned, peer closed, cancelled or timed out.
- A channel write, call or reply reads its message into one buffer, so a debug build no longer
  overflows a user thread's stack.

### Memory

- Memory objects live in their world's arena, seal read-only or for execution against a code
  quota, and every user page is the image of a mapping record over one.
- Every frame is zeroed before it returns to the free pool, and a seal yields the sealed frame only
  after its flush completes.
- Page-table entries are atomic, and every unmap, rollback and direct-map downgrade shoots down the
  processors that may hold the translation.
- A task maps only object frames, so ring 3 cannot reach a task's record or stack through a data
  frame it maps.

### Proofs and models

- Proven in Verus: channel-state, frame-space, handle-space, lock-order, memory-object,
  object-pool, slab-layout, tlb-generation, wake-state and world-tree.
- TLA+ models of the ring, ring memory, wakeup, shootdown, pinning and the call path run under
  `cargo xtask model-check`, each with mutants it must catch. A model of the endpoint re-home, with
  its mutants, is run by hand.

### Direction

- Bedrock is Rust end to end and plans no Wizzy or Realm work (D-741, D-742). It runs a stock Linux
  in a world for the hardware it does not drive.
- Only a world manager in the root world runs worlds, on keyed orders from one control system. A
  tenant's world reaches only its own network, starts as a reseeded copy of a frozen box and reads
  reused storage as zeros (D-743 to D-748). `docs/roadmap.md` section 8 lists what is still open.

### Working rules

- Agents run no tests unless the owner asks, and the hosted checks start only by hand.
