# Statements

What must be true of each core piece of the kernel. Code is built against these statements, audits
attack them, and the Verus proofs at each milestone in `docs/roadmap.md` section 3 are stated
against them. A statement changes only together with the code it governs.

## Frames

- **Ownership.** Every managed frame has one record. Its owner is free, the kernel, a page table, a
  device or one live arena. An arena's frames are exactly the frames whose record names it, and the
  owner counts sum to the managed count.
- **Colour.** A frame's colour is its frame number modulo the colour count, which is fixed at boot.
  An arena allocates only colours in its mask, and a child's mask lies within its parent's. For each
  colour the unused reservations of all arenas never exceed the free frames of that colour, so a
  reserved frame can always be allocated.
- **W^X per frame.** A frame is writable or sealed. In every address space, the direct map included,
  no mapping of a writable frame is executable and no mapping of a sealed frame is writable. A frame
  becomes sealed only when no writable mapping of it remains in any table or TLB, and writable again
  only after it is released and no mapping of it remains. A guest's nested tables are the one
  exception: they let the guest execute its own writable pages, which no address space maps.
- **Kernel execution.** In the kernel half only the image's text and the sealed frames of live
  extensions are executable. No leaf there is accessible to ring 3, and no stripped root maps the
  code window.
- **Zero on crossing.** A frame that passes from one owner to another holds only zeros at that
  moment. Memory that ring 3 or a device can reach is built only from frames known to be zero.
- **Crash log.** The crash log's bytes belong to no frame record. No allocation, device mapping, DMA
  domain or user mapping names them, and at most one holder in the kernel can touch
  them. A boot reports a recovered panic only when the region holds one complete record, whatever
  wrote it. A panic is stored only after the earlier record was read and cleared. Its trace is stored
  only once the panic is complete, and nothing done for the trace can undo that.
- **Boot provenance.** Only the memory map the bootloader handed over can start the allocator or
  open firmware memory. No safe caller can build a value that does either.

## Randomness

- **Seeding.** No random output exists before the generator has absorbed 256 bits from `RDSEED`,
  or from `RDRAND` on a processor without `RDSEED`. Ring 3 does not open before that.
- **Erasure.** Every output is produced under a key that is overwritten before the output is
  returned, so captured generator state reveals no earlier output.
- **World keys.** Each world holds a key drawn fresh from the generator and never derived from its
  parent. A value derived from the key is stored once and never recomputed. A copied world gets a
  new key, so two copies never share randomness produced after the copy. A replay is the one
  exception: it takes the key of its recording from the log. The key only scatters handle values
  and addresses inside a world and names nothing in another. The random stream of a replay that goes
  on live is keyed from the generator, so it repeats no byte of its recording.

## Clock

- **Trap.** On every return to ring 3, `CR4.TSD` is clear exactly when the running world holds the
  raw time right. A clock instruction from any other world faults and retires its thread.
- **Served time.** The time a world is served never goes backwards. In normal mode it is a multiple
  of the world's precision. All worlds' grids share one origin and every precision is the root's
  times a power of two, so worlds that compare readings resolve nothing finer than the finest
  precision among them. A clone or a loaded world starts at the captured time and never reads below
  it, however short this boot has been. In recorded mode it changes only inside a kernel entry
  and equals the logged value, and every deadline of the world is decided from it.
- **Limit.** A processor cannot trap `RDRAND`, `RDSEED` or `RDPID` outside a virtual machine, nor
  `CPUID` on every model. It also shows ring 3 its interrupts: a return from one clears a null
  selector left non-zero in a data segment register, and ends a hardware transaction where those are
  enabled. It names its own features to ring 3, and the kernel masks none. The log of a recorded
  world holds none of this, so a program that looks for it does not replay. A world with two threads
  or a device can count time. Only the software in a guest whose world lacks the raw time right is
  denied every such source, and only its replay is exact by construction.

## Kernel entry

- **Context token.** A `ThreadContext` exists only on the running thread's own kernel stack while
  the trap depth is zero. `wost` mints one only at boot entry, at thread start and at the handoff
  from a ring 3 entry. Trap code cannot name one, so it cannot block, and every allocation for a
  user request takes one.
- **User frame.** While a thread serves a ring 3 entry, its user registers are the frame at the top
  of its own kernel stack, touched only by the entry and exit assembly and that thread's handler.
  Ring 3 resumes exactly the frame the return check accepted, with interrupts off from the check to
  the return.
- **Preemption.** A handler for a ring 3 entry starts with no lock held and may be switched out at
  any interrupt it takes outside a spin lock. Trap code never blocks and never switches; a ring 0
  interrupt switches only at its exit, as Exit switch states.
- **Interrupt stack.** In ring 0, the trap phase of every vector except NMI, double fault and
  machine check runs on this processor's interrupt stack, from the moment the processor's entry
  area is loaded. That stack sits above an unmapped guard page and is mapped in no stripped root.
  A trap taken while the trap depth is non-zero stays on the stack it arrived on.
- **Thread stack bound.** At its exit switch, a ring 0 interrupt holds at most `EXIT_SWITCH_BOUND`
  bytes (1 KiB) of the interrupted thread's kernel stack: the pushed frame, `dispatch`, `trap`, the
  exit switch and the switch's own words. This is checked at every exit switch.
- **Exit switch.** The scheduling decision for an interrupt is made by trap code with interrupts
  off. The thread switch it chose runs only after trap code has returned to the interrupted
  thread's stack and the trap depth is zero again, so no switch saves a stack pointer into the
  interrupt stack or an IST stack.
- **Depth.** The trap depth is non-zero exactly while trap code runs, and zero at every thread
  switch.
- **Barrier.** On a processor that offers IBPB, one executes between the last ring 3 instruction
  under one user address space and the next ring 3 instruction under a different one.

## The ABI and its witnesses

- **One source.** Every value that crosses ring 3 is defined once, in `libs/native-abi`, and the
  kernel and every program name it from there. Each layout carries a version. A change a reader can
  see bumps that version in the same commit, and a program refuses a version it was not built for.
- **Verdict by record.** The gate decides a boot only from boot records and the exit code, and an
  unparsable or unknown record fails it. Only the kernel writes records, and no bytes a program
  controls can form one.
- **Unsafe.** Outside `wost`, `unsafe` appears only in the ring 3 runtime `witness/rt`. Each of its
  exports is sound for any caller that keeps three rules. The address given to `Ring::mapped` or
  `Data::mapped` holds such a page for the program's life. One thread at a time uses a ring. A
  submission names no address of the program's own image or stacks.

## Worlds

- **Copy.** A snapshot contains only a frozen leaf's admitted state. An unsupported
  reference refuses capture. All continuations in a clone see the same fresh identity
  and start after every process is installed. Writable pages and rings are private.
  Each shared backing survives the last translation that can reach it.
  Aliases of a deferred writable object in one clone resolve to the same private pages
  after its first write; no source translation remains before that clone can write them.
  Reuse across process images requires identical seals, extents and object bytes.
  Translating a saved handle preserves the slot, generation and rights, and
  resolves only to the corresponding private copy. A stale handle stays stale.
  Sealed contents a handle names are captured once per process image, and a clone
  that borrows their frames can neither write nor unseal them.
- **Guest.** A world has at most one guest, named by one handle that never leaves the
  process that made it. The world's arena pays for all of it, and its frames return
  before that arena closes. At most one thread uses it at a time; any other call or
  capture answers `BUSY` and changes nothing. A run ends once its process is dying.
  A snapshot holds only a started guest that no thread is using. No clone sees a write
  another clone or the captured guest makes, no guest is saved to a volume, and a
  clone's guest counter never reads below the captured one. A guest that owns a device is
  never captured.
- **Reconnect.** Each process image has at most one endpoint slot, and neither the
  endpoint's queue nor its peer enters the snapshot. In a clone the slot is dead or,
  in the first process alone, holds the endpoint the cloning caller gave up, under the
  rights captured. The caller never gains a right through that move. The endpoint
  belongs to the caller or to the clone, never both: a refused clone leaves it with the
  caller, and no thread of the clone runs before the move.
- **Recorded start.** A recorded world is a clone of a resident snapshot with one process, one
  thread, no descendants, no raw time right and no guest. A snapshot that does not fit is refused
  before a world exists. The log's first record is written before the clone's thread runs and holds
  the ABI versions, the world key, the snapshot's identity, and the identity and time the clone
  starts with.
- **Later starts.** The log of a recorded world names a snapshot of it only if the capture ended
  while the world was parked at the checkpoint it leaves next, and it names the newest. A clone made
  from such a record is served what the captured world is served from there on: the same key,
  identity, time, handles, ring, memory, placements and registers. What the snapshot lacks is given
  the same value in both, or no such record is written. The captured world leaves the checkpoint
  only at an entry and stack a thread may start on, and so does a replay whose log says that it was
  captured, whoever wrote that.
- **Recorded inputs.** What a recorded world observes through the kernel is a function of its
  snapshot, its log and its own steps. It is served only the calls and operations on one list, no
  handle enters or leaves it but the reply right of a call it receives, and no other world spawns,
  lends or grants into it. A record precedes its effect: the bytes are in the log, and are the
  reader's, before ring 3 runs again and can see the page, ring, buffer or register that carries
  them.
- **Recorded outputs.** No message, call, reply or close of a recorded world takes effect outside it
  before every earlier record is the reader's, and neither does the end of a call it gives up at its
  deadline. A dying world, whose last inputs are not logged, sends nothing. The world also hands
  over all it wrote before it sleeps. What a read shows outside, room in the queue and a call taken
  or abandoned, is not an output in this sense and can be seen first.
- **Log.** Record sequence numbers start at 1 and have no gap. A replay that begins at a later start
  takes its number, which must be below 2^63, and requires each one after it. A record is never
  dropped while its world can still return to ring 3, and no unread byte of a log with memory of its
  own is overwritten: a thread without room waits, and a kill ends the wait. The reader's position
  moves only forward and never past the writer's. No world but the root can map the log's memory,
  the kernel never reads a recording back or prints from any log, and closing the log ends its
  world.
- **Replay.** Equal logs give equal states: two replays of one log from one snapshot that both reach
  a record have shown their program the same registers, ring, buffer, time and handles up to it. At
  each point where a recording writes a record, a replay either computes the same record or stops. A
  replay starts only from a snapshot with the identity and with the ABI versions its log names, or
  no world exists. That is the snapshot the log was recorded from, or an import of it, if each
  stream the root imported is one a kernel exported.
- **Replay input.** The root can change the log while the kernel reads it. Each record is copied once,
  and only the copy is checked and used. No log byte can panic the kernel, make it read outside the
  log's memory or write outside the replay's own descriptor and room. A log that ends early makes the
  thread wait until more is handed over, the log is taken over or the world is killed.
- **Replay confinement.** No message, call or reply leaves a replay before it goes on live. Until
  then the log alone answers for its outside endpoint, writes there are answered and not sent, and a
  reply right it mints names no caller. One thing shows earlier: once a takeover has connected the
  endpoint, a `Close` of it that the program repeats from the log, or the end of the world, closes
  the new peer while records may still be unread. A replay that fails a check is killed before its
  thread can return to ring 3, and its log answers with the number of the record and the check that
  failed.
- **Takeover.** A replay goes on live only after its root said that the log is final, used every
  record it was handed and agreed with each. From there it writes the same log with no gap in the
  sequence, and replays of the whole log agree. A log that has ended takes no further record, taken
  over or not. Each input the log holds is taken once, and none after the switch comes from the log.
  A call whose wait the log shows past its deadline is not sent again. The world gains the peer of
  the one endpoint the root gave up and no other authority. Its time never goes back, and its thread
  does not sleep before it has looked at what came in earlier.
- **Takeover limits.** An output whose record was lost with the first world leaves twice, and an
  input that world took without a record the reader has is gone unless its sender repeats it. The
  kernel does not stop the first world: the root must see that it is no longer heard.
- **Replay limits.** What came from outside is supplied and not compared, so a log altered there is
  noticed only where the program then acts differently. The sources under Clock, Limit are not in a
  log. So a log replays on another machine only if both processors agree in what the program looks
  at. An import refuses a snapshot unless they agree in the feature words of `CPUID` leaves 1, 7 and
  `0x8000_0001`, the enabled extended-state components and the number of cache colours. It does not
  see `RDRAND` and `RDSEED`, the other leaves, such as model, brand, cache and topology, what an
  instruction leaves undefined or does otherwise on another model, nor a processor of the machine
  that differs from the one it started on. A program that depends on one of these may take another
  path there. A replay with fewer frames than its recording may stop at a refusal the recording did
  not meet, and one that runs while the kernel loses its clock may stop at an answer the recording
  did not get.
- **Diff.** The same process ordinal and aligned virtual page must resolve in
  both resident images. Compare every byte at its mapped object offset once.
  Report the exact count and least differing index, or the page length as the
  index if and only if all bytes match.
- **Digest.** The digest of a resident snapshot is a function of the save stream without its
  accessed words. That stream decodes one way, so a digest changes with any served time,
  continuation, handle, ring, placement counter or mapped byte it holds. A guest and a stored
  snapshot are refused, and nothing is written unless the whole snapshot was hashed.

- **Store resume.** A receipt names exactly the bytes of one published snapshot.
  Loading it requires the same volume owner, length, digest and ABI versions.
  The header round-trips the colour grant, limits, clock policy, elapsed time
  and process count. The count is positive and fits the thread budget. Elapsed
  time falls on the saved clock grid.
  Sparse expansion must reproduce every omitted zero and every retained byte
  without overwriting unread input or exceeding the receipt's expanded size.
  Failure exposes no partial world. The table mixer crosses the store. World keys,
  generator state and process references stay out of the archive.

- **Export.** The stream of a snapshot holds all that its archive holds and no world key, generator
  state or kernel address. It is written from an image nothing can change, into an object of the
  root that cannot be sealed or freed meanwhile.
- **Import.** A snapshot made from a stream is one that the checks of a stored image admit, so a
  world cloned from it holds no right or mapping that a captured one could not. Each byte is read
  once, the digest covers what was read, and no handle to the snapshot exists before the digest
  agreed. An increment is joined only to a base with the identity it names. The code it brings is
  charged to a quota whose handle the caller holds. An import of a stream a kernel exported, over a
  base that is itself such an import or the original, has the digest of the snapshot that was
  exported. The digest does not say who wrote the stream: an altered one can give another image the
  same identity.

- **Freeze.** A live leaf freezes only with at least one parked thread, every charged
  thread parked and no spawn in progress. Each parks once per resume generation after
  its ring has drained. Refusal at barrier admission clears that checkpoint's saved
  continuation and consumes no seat. No spawn or child joins while frozen. Resume
  advances the generation before waking the waiters. Death also releases a parked
  thread.

- **Tree.** A world is live, dying or dead. Its path lists its ancestors and is at most 16 long. Its
  descendant set holds exactly the worlds whose path contains it. Creating a world enters it into
  every ancestor's set or into none. Once a world is dying nothing joins its descendants, and every
  descendant is dying before the world is dead.
- **Kill.** A dying world closes after its descendants detach. The reaper processes other
  work while it waits. Every frame returns once, zeroed, to the nearest live ancestor.
- **File work.** Each world's queued and running requests fit its own FIFO. Only the matching
  operation can claim a turn. It keeps its slot across a partial lookup or seek, and a cancelled turn
  cannot complete against a reused pending slot. The frame returns after the last turn leaves.
- **Metrics.** A world's counts start at zero before it is published and never fall while it lives.
  Every gate call is counted before it is served, every submission before it is admitted, and every
  sent message and reply before it can be read, so a reader who learned of an event from the world
  finds it counted. A received one is counted before the read or call that takes it completes. A
  read during other work is no snapshot across fields or processors. The count of interrupts, which
  other worlds can raise, is given only to the root.
- **Trace.** Each processor's ring has one writer at a time, which never waits. A reader gets every
  record whole and in order, or finds it in the count of lost ones. The trace enters no world but the
  root, and no record reveals a kernel address.

## Guests

A guest is hostile. It runs its own ring 0 and controls every register, page table and instruction
in it.

- **Memory.** The processor reaches guest memory only through nested tables that name frames of the
  guest's own arena, or frames of the image it was cloned from. An entry that names an image's frame
  never admits a write. A guest that owns a device also reaches that device's registers, uncacheable
  and never executable. The processor asks for write permission at every level, so nothing
  below it can be written. Two guest addresses take the same entries only when they lie on the same
  page, so replacing one page's entry changes no other page. A stale translation of a replaced entry is flushed before the guest runs again, on
  every processor it runs on.
- **Owned device.** One world at a time holds the grant of a device and one guest at a time owns the
  device. The device reaches the RAM of its guest and nothing else, all of which is present before
  the device may send a request. No frame it could reach is used again until bus mastering is off
  and the drain of its domain has completed. When either is uncertain the frames are withheld for
  good.
  The device serves another guest only after a reset that is seen to have worked.
- **Messages of an owned device.** A device's interrupt raises the one vector the kernel gave it and
  no other. The guest reaches neither the message table nor configuration space. A message is held
  until a run of the guest takes it, and messages that come before then can arrive as one. A device
  that sends more than eight before a run takes them, or more than 25,000 in 100 ms, loses bus
  mastering until its next reset.
- **Registers.** The guest reaches a model specific register without an exit only where the
  processor swaps its value: SYSENTER and the segment bases, and reads of the syscall registers and
  the processor number. Every other access exits, and one the engine does not name faults. What a
  guest reads of the host is the set of vulnerabilities its processor does not have.
- **Control state.** Whatever the guest writes to `CR0`, `CR4`, `EFER`, the page attribute table or
  a listed register, the state it runs with is state the processor accepts at an entry: paged
  protected long mode, caching on, native errors, canonical addresses and defined memory types. No
  guest write turns off a bit the host holds. An interrupt or exception given to a guest has the form
  the processor accepts at an entry, one cut short by an exit included.
- **Interval.** A processor holds a guest only inside one interval with interrupts off. When the
  interval ends no control structure is current, VMX is off and the host's registers, extended state
  and descriptor tables hold what they held before. The exceptions are `CR2` and the syscall
  registers, which the host never reads with the syscall instruction off, and the `fs` and `gs`
  selectors, which end null over unchanged bases.
- **Prediction.** No branch the host takes after a guest exit is predicted from what the guest
  trained. A processor that cannot promise that, or whose L1 data cache a guest could read, runs no
  guest.
- **Orders.** The manager creates, copies, stops or kills a box only on an order whose tag the
  control system's key made and whose sequence is above every order it admitted before. A refused
  order changes no box that ran before it. Nothing a guest or a monitor sends is an order.
- **Faults of a box.** What a box holds, sends, refuses or leaves pending can end that box, delay an
  order by a bounded time or have one refused for want of memory. It ends no other box and never the
  manager.
- **Trust groups.** A box belongs to one trust group from its creation to its end. It is copied from
  a box of the same group or from the frozen image, which was taken before anything was typed into
  it. Boxes of different groups share no running box and no writable memory.

## Arenas

- **Containment.** Every kernel object made for a world's request lives in a frame that world's
  arena owns, and such a frame holds only that world's objects and data. Objects name each other by
  index and generation, never by address, so an arena's contents are a value. A reference into
  another world is weak, with bounded exceptions. A scheduler list holds a thread until it leaves
  the list. Admitted file work holds its payer's world until the turn completes or is cancelled.
  A child's copy-on-write mapping holds its ancestor's sealed initializer until the last cached
  translation from that mapping is gone.
  An inherited executable retains its ancestor's sealed backing through the same barrier.
  Each child owns a local object and receives no handle to that backing.
  A clone's object over sealed captured contents, and a clone's guest over its captured
  pages, retain the root's frames in the same way.
- **Refusal.** An arena never uses more frames of a colour than it has reserved. A request past the
  reservation returns a refusal to its caller and changes no state, in that world or any other.
- **Separation.** Nothing a world does allocates from another world's arena or lowers its free
  reservation, with one exception: a spawn into a descendant world is charged to that descendant.
  What a foreign world may cause to be recorded in an object is prepaid by the object's owner at a
  bound fixed when the object is made.
- **Accounting.** A world's charge is its frame count times the frame size, and no byte a world
  causes lies outside its frames. For each colour, the reservations of all arenas plus the kernel's
  own frames never exceed the managed frames.

## Processes

- **Life.** A process is running, then exited with one status, then released. The status is written
  once, after every thread slot has returned to the world and before any observer wakes.
  Every accepted wait completes once with it. Its threads,
  address space and handle table are each released exactly once, by steps that cannot refuse.

## Handles

- **Table.** Each process has one handle table, in its world's arena. A handle resolves only in the
  table that issued it. A handle made from another handle to the same object never has a right its
  source lacks; a handle to a new object, such as an opened file or a sealed memory object, has
  exactly the rights its operation names. A handle value is a function of the world's key, the
  process, the slot and the generation, and a slot retires rather than repeat a generation.

## Memory objects

- **State.** A memory object is writable, sealed read-only or sealed executable, and moves only from
  writable to sealed. A mapping of its frames is writable only while the object is writable and
  executable only when it is sealed executable, in every address space, the direct map and every
  IOMMU table.
- **Seal.** A seal succeeds only on the object's single handle, with no live write reference, and
  for execution only with quota that covers its pages. A write reference is released only after
  every TLB that may hold its translation has been flushed. Success consumes the handle and returns
  exactly one new one; a refusal changes nothing.
- **Execute.** The execute right exists only on a handle that a seal for execution produced, or on a
  narrowed copy of one. The live sealed executable pages charged to a quota, those of extensions
  included, never exceed its limit, together with the pages it has granted to living children. A
  program seals or loads only against its own world's quota, and only a handle that descends from
  the root's first one can load code for ring 0. A child's limit is what its creation took from its
  parent, zero without a grant, and goes back exactly once: when the creation fails, or when the
  child ends and nothing is charged to it. A descendant may reuse executable frames only with zero
  writers, a completed seal, compatible colours and a separate debit for the full object to the same
  payer. Aliases share one debit until the last mapping has been flushed.
- **Mappings.** Every present user page-table entry is the image of one mapping record. Unmap and
  protect only remove permission. A frame returns to its arena only when its object has no handle,
  mapping or pin and every flush that covers its removed translations has completed.
- **Sharing.** Only a shareable object enters another world, and there it is a weak name. A
  mapping of it in another world holds one of the mapper slots its creator prepaid, at most 64.
  Every such mapping is removed and flushed before the object's frames return, and, when the
  owner world dies, before any of its processes begins releasing its handles after the death.
- **Loading.** A user thread starts only inside an executable mapping of a sealed executable object
  in its own address space. The kernel parses no executable format.

## Channels

- **Conservation.** A handle moved in a message is in exactly one place: the sender's table, one
  inbox entry, the staging of the caller awaiting a reply, or the receiver's table. A refused send
  leaves every handle in the sender's table with its value and rights. Once a message is committed
  its handles never return to the sender: a handle in a discarded entry, a cancelled call or a dead
  table is destroyed with it. A write refuses a handle that may not enter the peer's world; one that
  reaches that world in a re-homed inbox arrives dead and is released with the old record in its
  own world.
- **Single holder.** An endpoint is named by exactly one handle or one committed inbox entry at a
  time. Its handle cannot be duplicated, so a move always carries the only reference a program
  holds.
- **Order.** Each committed message is read once, in the order its endpoint committed it, or is
  destroyed with the endpoint. Calls and messages share that order.
- **Waiting readers.** The endpoint wakes the oldest armed reader first. Cancelling
  a reader preserves the order of every other reader. A full queue refuses another
  reader without changing its contents.
- **Call.** Each call has exactly one outcome: a reply, abandoned, peer closed, cancelled or timed
  out. A reply right names one call and succeeds at most once. A call the server received is never
  reported as peer closed.
- **Cost.** An inbox is paid for by its holder when the endpoint is made, and a send to a full
  inbox is refused and changes nothing. An endpoint moved in a message stays in its sender's arena
  until the receiver reads it into its own.
- **Donation.** A synchronous receive charges the caller whose message it took. A nested
  loan names the root and immediate call generations. An expired loan cannot be renewed
  by reusing a thread slot.

## Events

- **Count.** Each process has one event count. It starts at one, or at the captured count in a clone.
  It only rises and never wraps: an advance past the last count is refused and changes nothing. Only
  the process and holders of a handle to its event can advance it, and only the process reads it.
- **Wake.** A thread in `EventWait` or a pending `EventRead` whose last count differs from the
  current one is not left asleep: it ran, or a wake that will reach it is on its way. An `EventRead`
  needs a thread in `RingWait`, now or later, to complete.
- **Raise.** A raise from another process does constant work, whatever number of threads the target
  parked. It returns no count, allocates nothing and records nothing in the target but the count
  and the wake marks.
- **Weak name.** An event handle keeps no part of its process alive, and repeated raises cannot delay
  the release of an ending process's record without bound. A raise answers `DEAD` once the process
  is ending or gone.

## Rings

- **Pending operation.** While a thread sleeps in `RingWait`, no pending operation of that ring is
  ready or past its deadline without a wake that will reach the thread. This holds for an operation
  another thread submitted after it fell asleep, also when it was ready at admission, and for a call
  whose peer answered while another thread was ending it. A completion posted after the caller last
  read the completion tail it names ends the wait, so none is missed between that read and the
  sleep.

## Processors

- **Sharing.** On one processor, local work and each runnable child subtree have equal
  weight. Thread creation inside one subtree cannot increase its weight beside its peers.
- **Migration.** A move transfers excess service once for each inactive source branch.
  Active siblings keep their own keys. A move neither charges the work again nor credits
  the source for completed work. Reusing an account slot cannot inherit a prior generation's
  local debt.
- **Per-processor state.** In ring 0 the `GS` base names this processor's entry area, and in ring 3
  it is zero. A thread runs on at most one processor. While a thread is on a processor, no other
  processor picks it, frees its stack or reuses its switch record.
- **Lock order.** Every lock has a rank. A processor takes a lock only above every rank it holds,
  and two locks of one rank only in ascending order of their objects. Under a leaf guard no
  caller-supplied work, block, flush wait, interrupt wait or user copy runs.
- **Wakeup.** Each thread has one wake word. If a waker claims a thread's wait after the thread
  registered, the thread is not left blocked. A blocked thread is always linked where a waker can
  reach it, and a wait completes once.
- **Shootdown.** A frame or table returns to its pool only after every flush that covers a removed
  translation has completed on every processor that could reuse it. A merged request targets
  the union at the newer generation. A CPU behind either request stays behind the merge.
  Both PCIDs of a retained pair are invalidated before acknowledgement. Reassigning a pair
  flushes both tags before their next use. An idle task that keeps a user root keeps it
  published, and the root returns to its
  pool only after every processor has left it. Only a space's threads and an idle task run on
  its root, and a task that borrows a root is bound to none. No processor waits with interrupts
  off or a spin lock held.
- **Queues.** A runnable thread is on one queue, on one processor, or on both only while it is
  being switched out; it is on neither only inside one move made with interrupts off. A thread is
  picked only by the processor whose queue holds it, and never while it is still on a processor.
- **Grace period.** A dead world's frames are zeroed and reused only when its threads are off every
  processor, no pin or kernel-held count on it remains, and every flush of its address spaces has
  completed.
- **Panic stop.** Before a panic releases any lock by force, every other processor has acknowledged
  a stop and never resumes. If one does not answer in bounded time, no lock is forced.
- **Clock publication.** One processor owns the clock. A reader on any processor sees a rate and
  origin that were published together.

## Devices

- **82574L completion.** A post leaves one slot free and never overwrites an
  outstanding descriptor. Only a done head retires. A successful transmit
  carries no error and a delivered receive is a complete, error-free frame
  within the buffer limits. A batch wait checks the descriptor immediately
  before each tail, including when a tail wraps to zero.
- **Network queue.** A program rings, reads the addresses of or starts a wait on a pair only through
  its handle, with the right for that side. A pair has at most one handle per loan generation. The handle
  works only in the process its loan is bound to, keeps nothing of the loan alive, and names no later
  loan.
- **Network interrupt.** A pending `NetworkInterrupt` whose last sequence is no longer the current one
  completes at the next ring wait, and a thread already in that wait is woken. The end of the loan
  counts as an interrupt. The handler does constant work for it, whatever number of threads wait on
  the ring, and it never wakes the ring of a process the live loan is not bound to.
- **VirtIO completion.** The used index advances at most through the submitted
  batch, including across wrap. Each accepted head belongs to a still-pending
  member and reports a length valid for its direction. Rejection leaves the
  pending set unchanged. Retirement requires every member and successful
  status for every block operation.
- **VirtIO stream.** A buffer is free, offered or held by the device. A completion is accepted only
  for a published buffer the device holds, at most once each time it is given, and a used index past
  the published count is refused. A receive longer than its buffer or shorter than the header is an
  error, and one too short for an Ethernet header is dropped.
- **NVMe completion.** For a batch of 32 reads, an accepted completion names its queue and
  one still-pending command. The submission head can only advance through submitted entries,
  including across wrap. It must have passed the named command. Rejection changes no batch
  state. Retirement requires all 32 commands.
- **DMA ownership.** Only the named driver world can take new foreign mappings of a
  live loan. A replacement cannot acquire it while a prior claim, mapping or revocation
  survives. A failed drain withholds the pages from reuse. An interrupt notification
  does not establish completion of an I/O operation.
- **Devices of a box.** A hostile guest controls every port value, ring, descriptor and buffer
  address, and reaches nothing outside its own memory through them. The device models read and
  write guest memory only through the monitor's checked accessor, and a chain whose address or
  total length overflows is refused. No guest input makes a model panic, allocate or loop without a
  fixed bound. One call takes at most 256 ring entries and visits at most 35 descriptors for each.
  A ring index, head, link or indirect table out of range, a loop, or a head that is still in
  flight sets `DEVICE_NEEDS_RESET`, and the device yields no work until the guest resets it. The
  monitor sees a block transfer only when it is a whole number of sectors inside the disk, and
  never a write to a read-only one. A token finishes at most once, and one from before a device
  reset completes nothing. A guest can lose its own interrupts, data or progress; it
  cannot name another box's.
- **Network of a box.** A box sends frames only under its own address, and receives only frames for
  that address or for broadcast. No frame passes between boxes inside the machine.

## Shared rings

- **Hostile peer.** Whatever the peer writes, a side reads and writes only inside the ring, copies
  each message out once and hands on no message longer than its slot. A peer index is used only when
  it lies between what this side last did and one ring length from there. Any other index or length
  ends the use of the ring with an error.
- **Order.** Between two sides that keep the protocol, each message is read once, whole and in order,
  and a slot is written again only after its consumer released it.
- **Wake.** When one side sleeps on a ring and the other publishes or releases, either the sleeper
  sees the new index before it sleeps or the other side sees the sleeper's word and raises its event.

## Network service

- **Tenant arrivals.** The driver gives a frame only to the tenant whose Ethernet address is its
  destination, or to every tenant when that is the broadcast address. A full ring loses and counts
  frames of its own tenant only and delays no other.
- **Tenant filters.** A frame reaches the ring of a tenant that has a filter only if that filter
  passed the same bytes, and each frame it refused is counted once. A filter sees only frames for
  its own tenant or for all. A refused program stops only its own tenant.
- **One card owner.** Only the driver's world holds the loan. The stack's world reaches the card
  through the shared rings alone, and the driver holds no handle to their memory.
- **Driver sleep.** An arrival, or a frame the stack published while the card has room, is either
  seen before the driver sleeps or ends that sleep.
- **Failure of a side.** Nothing the stack writes or withholds makes the driver touch memory outside
  the rings and its own. The death of either process leaves the other's memory intact: the driver
  ends when it next uses a dead stack's memory or event, and a stack outlives its driver.

## Sockets

- **Form.** Each request and each claim has one encoding. The decoder refuses every other kind, length
  and value, and no input makes it panic.
- **Hostile program.** Nothing a program writes into its session or its channel makes the stack
  read or write outside that session's object, wait for the program, panic or end. A message of no
  known form, or a request out of its order, ends the session and touches no other. The channel is
  not read after the greeting.
- **Separate tenants.** A session acts on the one tenant the supervisor opened it for. No message
  names a tenant, and an area, a claim and a listener are looked up only among that tenant's.
- **Claims.** Each accepted connection is adopted at most once, by the first session of its tenant that
  presents its index, generation and random word. A wrong one of these draws the same answer. A
  connection nobody adopted ends 10 seconds after the stack accepted it, or with its listener.
- **Handoff.** Moving a listener's endpoint loses no claim if its giver lives until it is taken. One
  that the endpoint cannot take while it moves is offered again until its connection ends. The
  connections a program has adopted stay with it.
- **Fair sharing.** While two tenants both have frames to send, the lengths of their frames, each
  counted as at least 256 bytes, differ by at most 36 KiB over any stretch of time. In each pass of the
  stack a tenant's arrivals, each of its sessions and its frames take at most 32 KiB and one message
  or frame each, so every tenant's next turn comes after a bounded amount of work.
- **Source addresses.** Every frame that leaves for a tenant is written by that tenant's stack and
  bears its addresses. No program supplies a frame.
- **Dead tenant.** Once the stack has retired a tenant and sent what was left, it holds no session,
  listener or connection of it, and no frame to its address is answered.
- **Order of a stream.** An area carries one connection at a time, and the program can use it again only
  after the stack has taken everything sent on it before the close. Bytes, and the end that follows
  them, arrive in the order they were sent.
- **End of a program.** Once a session has ended, the stack keeps no mapping, handle or connection of it.
  Each connection it had adopted is reset.
- **Idle stack.** An arrival, a message or room that the last pass lacked is either seen before the
  stack sleeps or ends that sleep. An idle stack sleeps until its earliest deadline.
- **Private memory.** Memory placed for a program's life is named by one reference, and no mapping,
  handle or shared window reaches it.

## Loss of a machine

These hold for `libs/takeover` with one arbiter that forgets nothing and identities that are never
reused, whatever messages are lost, repeated, delayed or reordered.

- **One holder.** The arbiter grants each term once, to the first that asked for it, and only the
  term after its newest. Every answer names the newest grant, so no two answers name two holders of
  one term.
- **Release.** A member lets a frame out only while it is `Alone`, or as the primary of a pair when
  the standby it paired with has acknowledged, in that term, every log position the frame depends on.
- **Claims.** A claim changes only what a member asks the arbiter, and only a grant of a later term
  ends it. A member that learns that another machine holds a later term lets nothing out again unless
  it is granted a term after joining anew.
- **What left is held.** All that has left any machine depends only on log positions that the holder
  of the next term has. A primary keeps its own log. A standby claims only when it holds the highest
  position anything depended on when the primary paired, and every later release waited for its
  acknowledgement. It may acknowledge until it learns of its grant, and then holds all it ever
  acknowledged and counts all it holds as let out.
- **One claimant beside the primary.** A primary leaves `Paired` only when it learns of a grant of a
  later term, its own or another machine's, so in one term at most one other machine becomes
  `Following`. It does so only on a pairing message that names it and its term. A member never joins
  a term it already had a part in.
- **Caller of a member.** Every frame the machine sends from the service's address goes through
  `release`, those it makes itself included, with the log position read after the frame was taken.
  `hold` is called only for a whole snapshot, its `Start` record and every whole record up to the
  position, all of one term, and none of it is given up while the member lives. A standby that
  learns of its grant goes live with all it held and adds no record of the old primary. A member
  that turns `Idle` has its world destroyed. Positions are those of the world's whole log.
- **Messages.** A decoder accepts exactly the bytes an encoder writes for some value and refuses all
  others without a panic. A message's length is bounded before the receiver waits for it. The bytes
  of a snapshot or a log are never printed.
- **`bedrock-takeover`.** The driver's ring gets a frame from the service's address only from the queue
  of withheld frames, and only when `Member::release` allows the position it was queued with. That
  position was read after the frame was taken from the world, so it is past every record the frame
  depends on. Each position the program compares or sends is the end of a whole record. The queue
  keeps the order of the frames.
- **Its copy.** The kept log is the world's log, byte for byte, from the `Start` of its base on. A
  machine replaces a base only with a snapshot whose `Start` the kept log holds. With a standby, the
  holder first has the standby's digest of that snapshot, equal to its own.
- **Its room.** A world gets no frames from the request for a checkpoint until it was there, none
  after a takeover until its first checkpoint, and none while the kept log has less than 1 MiB free.
  What it logs of the messages it already had is at most a tenth of that. If the kept log fills all
  the same, the kernel's log does too, and then the world waits and nothing is lost.
- **A wrong copy.** A machine that finds its copy to differ from the holder's serves nobody from it.

## Extensions

- **Form.** Each program has one encoding: decoding an accepted program and encoding it again gives
  the same bytes. Any other bytes are refused, and no input makes the decoder or the checker panic,
  overflow or take more than one pass over at most 448 instructions.
- **Checker.** An accepted program, on every context and frame, reads only registers it has written,
  words its hook has and bytes inside the frame. It ends after at most its declared cost in machine
  instructions, provided the emitted code keeps to the cost of each instruction, and gives exactly
  one verdict. A load outside the frame ends it with the hook's closed verdict. It stores nothing
  and observes nothing but the effects its hook admits, so no address reaches it unless the hook
  supplies one.
- **Proof of checking.** A `Checked` value exists only for bytes the checker accepted for the hook
  the caller named, and those bytes cannot change while it exists.
- **Machine code.** The code emitted for a checked program returns the verdict the form defines, or
  the hook's closed verdict where the form says so. It reads only the hook's context words, the
  bytes of the frame inside its length and its own stack, and writes only that stack and registers
  the calling convention lets it change or it restores. It has no indirect branch but its return, and
  every other branch lands on an instruction of the same code. It executes at most the program's
  declared cost, because the emitter refuses an instruction whose code is longer than its cost.
- **Translation of eBPF.** On every context and every frame shorter than 2^31 bytes, a program
  translated from eBPF gives the verdict that the eBPF program gives, with the meaning RFC 9669 and
  the Linux documentation of the packet loads give each instruction, except that a load at a
  negative offset is outside the frame. An instruction outside the subset, an unused field that is
  not zero and a read of a register that the path has not written are refused. On any bytes the
  translator ends after at most 448 slots and 1792 steps, does not recurse, allocate or panic, and
  writes nothing outside the caller's array. No check downstream relies on it.
- **Caller of the code.** The caller enters at the first byte, under the `sysv64` convention with
  112 bytes of stack, in memory that holds the emitted bytes and otherwise only traps. The word that
  blinds the program's values is random and unknown to its author. The context pointer names every
  word of the hook. For a hook with the effect frame, the frame pointer names `frame_length`
  readable bytes, fewer than 2^63.
- **Kernel door.** Every byte in the code window is one the emitter wrote for a checked program or
  a trap it wrote after one, and no safe caller can add another. The code is entered only at its
  first byte. It is mapped only after its frames are sealed and every processor has serialized past
  their writing. No processor runs it once its owner drops, and its frames and its place are used
  again only after every processor has flushed its translations.
- **Speculation of a load.** Past a mispredicted branch of a load, the processor reads only inside
  the frame or up to 8 bytes from its start. A frame can be shorter than that, so for a hook with
  the effect frame the caller's pointer names memory where reading those 8 bytes is harmless.
- **Rights policy.** Every derivation of a handle asks the rights policy of the world concerned, and
  a refusal leaves no new handle, except that a handle refused to a re-homed inbox arrives dead. The
  derivations are these and no others: a duplicate; a handle taken from a table by a message, a call
  or a reply; a handle that a message or a reply brings into a world, also when a re-homed inbox
  carries it; the right to answer a call; the staged space and the endpoint a spawn takes, and that
  endpoint in the new process; a file, directory or stored image that is opened; and the handle a
  seal gives. A handle that moves between worlds needs the policies of both. A policy never adds a
  right. The handle of an object just made for the caller is no derivation.
- **One policy.** A world has at most one rights policy. It is there before the world's first process
  or never, does not change while the world exists, and is that of every world created under it. No
  snapshot holds a world that has one.
- **Life of a policy.** The code of a policy stays mapped and charged to its quota while a world has it,
  whatever becomes of the loader's handle.
- **Filter code in ring 3.** An `IngressFilter` exists only once its page has been read back equal to
  what the emitter wrote for a checked program. That page is sealed, so its bytes never change. No
  submission through a `Ring` unmaps it, maps over it or starts a thread in it, and only `passes`
  enters it.

## Storage

- **Publication.** Data reaches stable storage before a root names it. A manifest or index
  page is written only after every block it names. Acknowledgement follows the root flush.
  The previous owner's data cannot be allocated again until the old root is durably
  retired. Sparse bytes return zeros. Publication and recovery hash contiguous chunks from
  offset zero through the declared length. Only the last chunk may be short. A different
  hash position stops the stream. Completion requires the full length and the expected
  digest.
- **Authority.** A delegated image identifies one digest on a fixed read-only root.
  A read uses the submitting payer, cannot exceed its admitted buffer and cannot grant
  a lookup or a write. A failed lookup releases its reserved handle slot.
- **Namespace.** An invalid packet or exhausted file, data or open-token budget leaves
  the tmpfs namespace unchanged. Unlink invalidates every open token for that file.

## Network protocol

- **Sequence numbers.** Two numbers have an order only when they are less than 2^31 apart. A
  connection keeps each of its windows below 2^30 bytes, and admits a peer's number by a window
  test against its own before it orders it.
- **Byte ring.** A ring holds a head, a length and a capacity, and takes its storage on each call.
  Storage of any other length is refused. A read returns only bytes the ring holds, a write lands
  only in its free space, and a write past the tail moves neither end.
- **Out of order data.** At most four ranges are held past the next expected byte, disjoint and not
  touching. A full set drops its farthest range. No byte of a range is acknowledged before the data
  reaches it without a gap, so the peer sends a dropped range again.
- **Initial sequence numbers.** A connection starts at a 4 microsecond clock plus SipHash-2-4 of its
  two addresses and ports under a 128-bit key. The key is given to the generator and never printed.
- **Total.** No frame, however malformed, and no call with a stale handle makes the core panic,
  allocate or loop without a fixed bound. Each refused frame is counted under one cause.
- **Separate stacks.** A stack reads and writes only itself, the storage passed to it and the
  caller's buffers. The crate has no mutable global. Nothing one stack does shows in another's values,
  and its timing is touched only through the processor they share.
- **Bounded tables.** Every table and queue has a fixed size and a stated answer when full. A SYN
  costs one half-open record, which lives at most 7 seconds, and never a connection. A handshake is
  lost when 128 others begin within its round trip, so a flood of that rate stops new connections
  and touches no open one. A connection its program has closed ends within 180 seconds, or 60 more
  in TIME-WAIT, whatever its peer sends.
- **Handles.** A handle names one socket of the stack that gave it, and the caller keeps the handles
  of two stacks apart. Once the socket is closed, the handle is refused and no later socket answers
  to it.
- **Blind attacks.** A reset ends a connection only with the exact next number. A SYN, or an
  acknowledgement outside the window of plausible ones, draws a limited challenge and changes
  nothing. An ICMP error must quote a number in flight, and ends only an unanswered SYN.
- **Neighbours.** A reply is believed only for an address the stack has asked for. A request sent to
  us never replaces an address that was asked for, and what it taught is checked on first use. An
  answer older than 60 seconds is asked for again on its next use, and serves until the answer comes
  or three requests a second apart have had none. Any host on the link can still answer a question
  first, as ARP allows.
- **Waking.** After `transmit` has answered that nothing is left, `next_deadline` lies later than the
  time given, and no source has anything to send before it.
- **Deviations.** Fragments are dropped, not reassembled. TIME-WAIT is 60 seconds and may be cut short
  when connections run out. There is no selective acknowledgement, timestamp, path MTU discovery,
  keep-alive, SYN cookie, IP option or urgent interface. An unknown IP protocol, and a datagram with IP
  options to an unbound port, draw no ICMP answer.
