# World pins under SMP

A proposal for Phase 8, not yet a decision. Nothing here has been measured.

## The problem

Every cross-world `channel::write` reaches its peer through `reach_record`, which calls
`registry::pin` (`kernel/src/channel.rs`, `kernel/src/world/registry.rs`). A pin is a
`fetch_update` on the world entry's `word`, and dropping the `Pin` is a `fetch_sub` on the same
word, which also holds the world's state.

On one processor that costs nothing worth noticing. Once the application processors run, every
core that writes to the same server world, such as the user-space network stack or a file server,
takes that word's cache line exclusive twice per message. The line then moves between cores on
every write. This is the reader count of a reader-writer lock, which gets slower with every core
that reads through it even when nothing ever writes: each acquire and release is a cross-core line
transfer of roughly 30 ns, against about 1 ns for an L1 hit. See Jon Gjengset, "The Cost of
Concurrency Coordination" (https://www.youtube.com/watch?v=tND-wBBZ8RY), from about 11:45.

## Why Phase 8 does not catch it

Phase 8's rule is that no lock from Phase 7 is replaced by a global one. The pin word is not a
lock, so it passes that rule, yet on the IPC path it behaves like one shared line per server.
Phase 8's acceptance is the witness on 2 and 4 CPUs, which shows the pin protocol is correct but
says nothing about how it scales.

## Direction

- Widen the Phase 8 rule to shared atomics written on the IPC path, not only locks.
- Make a pin touch only the pinning processor's memory. Two shapes fit the current protocol:
  - per-processor pin counts in each entry, each on its own cache line, that close and reclaim sum
    after the state has left `Live`;
  - no count on the fast path at all, with reclaim deferred until every processor has passed a
    quiescent point, so a pin is only a read of the state.
- Either way, pin against close and reclaim is a protocol, so it gets a TLA+ model beside the
  shootdown and lost-wakeup models in `cargo xtask model-check`.
- The choice between them is a `docs/decisions.md` entry once one is picked.

## How to tell whether it matters

Measure messages per second to one server world against the number of sending processors, on
real hardware rather than QEMU. A flat or falling curve past two senders is the sign. If servers
see few messages, this stays theoretical and the current pin word is fine.
