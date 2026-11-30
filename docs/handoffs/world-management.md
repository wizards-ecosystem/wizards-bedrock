# Handoff: world management

This file hands the world-management work to the next session. It lists what is decided, what is
parked and what is open, so work can start without the conversation that produced it. Each
decision lives in `docs/decisions.md`; this file only points at them.

## Decided

| Decision | What it fixes |
|---|---|
| D-742 | Bedrock owns everything needed to boot, run Linux in a world and be tested, including a small tool that manages worlds and a reference image. Hardware Bedrock does not drive reaches Linux by passthrough |
| D-743 | Only the world manager creates, starts, stops, clones and kills worlds. It is a Rust program in the root world, outside every Linux world, and no Linux world holds a world handle |
| D-744 | A screenless server is the first target. The world manager acts only on orders from one control system fixed at install, which proves itself with a key |
| D-745 | A tenant's world reaches only its own network: no channel to the world manager or to another world, and only the virtual devices Bedrock serves it |
| D-746 | The reference image is a small Linux that runs standard container images |
| D-747 | A tenant's world starts as a copy-on-write copy of a booted, frozen box. Each copy gets fresh randomness and its Linux is told to reseed; copies for different owners share only the untouched frozen image, read-only |
| D-748 | Storage reused from another world reads as zeros to its new owner until the owner writes it |

The roadmap carries these in section 2 (the World management, Storage and Linux rows) and in the
Phase 10 and Phase 12 mechanisms.

On a desktop, one Linux world holds the drivers Bedrock does not write and the desktop the owner
runs. Splitting network or USB into worlds of their own can come later. The desktop environment is
an ordinary Linux and plays no part in managing Bedrock.

## Parked until the laptop

- Who draws the screen. Either Bedrock runs a small compositor that shows one world at a time, or
  the GPU is passed to one Linux world, which is then trusted with every pixel on the screen.
- Who owns input, and whether one key always reaches Bedrock whatever a world does.

## Open

1. **The world manager's home.** `witness/` grows into Bedrock's ring 3 base; the directory name and
   the manager's crate name are not chosen.
2. **The control system's protocol.** The wire format, its versioning, the key type, how the key is
   installed and rotated, and what a refused order answers.
3. **The manager's own network.** The manager needs the stack service to hear the control system;
   which queue it holds and how its listener is limited are not set.
4. **The phase that builds the manager.** Phase 12 names the manager starting and cloning boxes;
   whether a first manager with a local order source lands earlier, beside Phase 7's supervisor,
   is not set.
5. **The reseed signal.** Which virtual device tells a copy's Linux to reseed, and how Bedrock
   checks that the guest did.
6. **How D-748 is enforced.** Zeroing a block on reuse, or recording which ranges an owner wrote and
   answering zeros for the rest. The object store's deduplication must not share a chunk between
   owners in a way that reveals one owner's data to another.
7. **The reference image's contents.** Which small Linux, which container runtime inside it, and
   how a standard container image reaches the world.
8. **A narrow request channel.** D-745 rules out any channel out today. If a later need appears,
   the ceiling considered was a fixed, versioned set of requests to the manager, each checked by
   policy and confirmed by the owner; nothing is planned.

## Research behind it

The comparison read Qubes OS (dom0, the GUI domain and its Admin API), the Xen hyperlaunch design,
Genode's Sculpt, the Fuchsia session framework, Spectrum OS's design page and a public container
platform's architecture and incident notes. Every one keeps world control outside the guests and
gives a guest no channel out by default. The notes are in the project's shared files as
`wizards/world-management-research.md`.
