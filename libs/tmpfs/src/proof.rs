use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::Handles;
use crate::arena::Arena;
#[cfg(verus_only)]
use crate::{FileId, Tmpfs, World, WorldId};

verus! {

impl<const H: usize> Handles<H> {
    #[verifier::type_invariant]
    pub(crate) open spec fn unique(self) -> bool {
        &&& forall|i: int| 0 <= i < H ==> match #[trigger] self.entries@[i] {
            Some((token, _)) => token != 0 && (token ^ self.mask) < self.next,
            None => true,
        }
        &&& forall|i: int, j: int| 0 <= i < H && 0 <= j < H && i != j ==>
            match (#[trigger] self.entries@[i], #[trigger] self.entries@[j]) {
                (Some((a, _)), Some((b, _))) => a != b,
                _ => true,
            }
    }
}

pub open(crate) spec fn fresh<const H: usize>(h: Handles<H>, mask: u64) -> bool {
    &&& h.mask == mask
    &&& h.next == 1
    &&& forall|i: int| 0 <= i < H ==> (#[trigger] h.entries@[i]).is_none()
}

pub open(crate) spec fn exhausted<const H: usize>(h: Handles<H>) -> bool {
    ||| h.next == u64::MAX
    ||| h.next == h.mask && h.next + 1 == u64::MAX
    ||| forall|i: int| 0 <= i < H ==> (#[trigger] h.entries@[i]).is_some()
}

pub open(crate) spec fn names<const H: usize>(h: Handles<H>, token: u64, file: FileId) -> bool {
    exists|i: int| 0 <= i < H && #[trigger] h.entries@[i] == Some((token, file))
}

pub(crate) open spec fn matches_token(entry: Option<(u64, FileId)>, token: u64) -> bool {
    match entry {
        Some((value, _)) => token == value,
        None => false,
    }
}

pub open(crate) spec fn issued<const H: usize>(h: Handles<H>, token: u64) -> bool {
    exists|i: int| 0 <= i < H && matches_token(#[trigger] h.entries@[i], token)
}

pub(crate) open spec fn installed<const H: usize>(
    h: Handles<H>,
    next: Handles<H>,
    slot: int,
    token: u64,
    file: FileId,
) -> bool {
    &&& 0 <= slot < H
    &&& h.entries@[slot].is_none()
    &&& next.entries@ == h.entries@.update(slot, Some((token, file)))
}

pub open(crate) spec fn opened<const H: usize>(h: Handles<H>, next: Handles<H>, token: u64)
    -> bool
{
    &&& next.mask == h.mask
    &&& token != 0
    &&& !issued(h, token)
    &&& h.next <= token ^ h.mask
    &&& (token ^ h.mask) + 1 == next.next
    &&& exists|slot: int, file: FileId| #[trigger] installed(h, next, slot, token, file)
}

pub(crate) proof fn lemma_token(ordinal: u64, mask: u64)
    requires
        ordinal != mask,
    ensures
        ordinal ^ mask != 0,
        (ordinal ^ mask) ^ mask == ordinal,
{
    assert((ordinal ^ mask) ^ mask == ordinal) by (bit_vector);
    assert(ordinal != mask ==> ordinal ^ mask != 0) by (bit_vector);
}

pub(crate) open spec fn removed<const H: usize>(
    h: Handles<H>,
    next: Handles<H>,
    slot: int,
    token: u64,
    file: FileId,
) -> bool {
    &&& 0 <= slot < H
    &&& h.entries@[slot] == Some((token, file))
    &&& next.entries@ == h.entries@.update(slot, None)
}

pub open(crate) spec fn closed<const H: usize>(h: Handles<H>, next: Handles<H>, token: u64)
    -> bool
{
    &&& next.mask == h.mask
    &&& next.next == h.next
    &&& exists|slot: int, file: FileId| #[trigger] removed(h, next, slot, token, file)
}

pub(crate) open spec fn without(entry: Option<(u64, FileId)>, file: FileId)
    -> Option<(u64, FileId)>
{
    match entry {
        Some((_, id)) if id == file => None,
        _ => entry,
    }
}

pub(crate) open spec fn purged<const H: usize>(h: Handles<H>, next: Handles<H>, file: FileId)
    -> bool
{
    &&& next.mask == h.mask
    &&& next.next == h.next
    &&& forall|i: int| 0 <= i < H ==> #[trigger] next.entries@[i] == without(h.entries@[i], file)
}

pub open(crate) spec fn unlinked<
    const H: usize, const W: usize, const F: usize, const N: usize, const B: usize,
>(
    h: Handles<H>,
    next: Handles<H>,
    token: u64,
    store: Tmpfs<W, F, N, B>,
    id: WorldId,
) -> bool {
    exists|file: FileId| #[trigger] names(h, token, file) && !present(store, id, file)
        && purged(h, next, file) && invalidated(h, next, file)
}

pub(crate) open spec fn invalidated<const H: usize>(h: Handles<H>, next: Handles<H>, file: FileId)
    -> bool
{
    forall|t: u64| #[trigger] names(h, t, file) ==> !issued(next, t)
}

pub(crate) proof fn lemma_invalidated<const H: usize>(h: Handles<H>, next: Handles<H>, file: FileId)
    requires
        h.unique(),
        purged(h, next, file),
    ensures
        invalidated(h, next, file),
{
    assert forall|t: u64| #[trigger] names(h, t, file) implies !issued(next, t) by {
        let i = choose|i: int| 0 <= i < H && #[trigger] h.entries@[i] == Some((t, file));
        if issued(next, t) {
            let j = choose|j: int| 0 <= j < H && matches_token(#[trigger] next.entries@[j], t);
            assert(i != j);
            assert(matches_token(h.entries@[j], t));
        }
    }
}

pub open spec fn valid_name(name: Seq<u8>, limit: int) -> bool {
    &&& 0 < name.len() <= limit
    &&& !(name.len() == 1 && name[0] == b'.')
    &&& !(name.len() == 2 && name[0] == b'.' && name[1] == b'.')
    &&& forall|i: int| 0 <= i < name.len() ==> #[trigger] name[i] != 0 && name[i] != b'/'
}

pub(crate) open spec fn live<const F: usize, const N: usize, const B: usize>(
    world: World<F, N, B>,
    file: FileId,
) -> bool {
    &&& file.slot < F
    &&& world.files@[file.slot as int].live
    &&& world.files@[file.slot as int].generation == file.generation
}

pub open(crate) spec fn current<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
    id: WorldId,
) -> bool {
    &&& id.slot < W
    &&& fs.worlds@[id.slot as int].live
    &&& fs.worlds@[id.slot as int].generation == id.generation
}

pub open(crate) spec fn empty<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
) -> bool {
    forall|i: int| 0 <= i < W ==> !(#[trigger] fs.worlds@[i]).live
}

pub open(crate) spec fn present<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
    id: WorldId,
    file: FileId,
) -> bool {
    current(fs, id) && file.world == id && live(fs.worlds@[id.slot as int], file)
}

pub open(crate) spec fn room<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
    id: WorldId,
    file: FileId,
    len: int,
) -> bool {
    &&& present(fs, id, file)
    &&& {
        let arena = fs.worlds@[id.slot as int].arena;
        arena.used - arena.lengths@[file.slot as int] + len <= arena.limit
    }
}

pub open(crate) spec fn full<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
    id: WorldId,
) -> bool {
    &&& current(fs, id)
    &&& forall|i: int| 0 <= i < F ==> {
        let f = #[trigger] fs.worlds@[id.slot as int].files@[i];
        f.live || f.generation == u64::MAX
    }
}

pub open(crate) spec fn created<const W: usize, const F: usize, const N: usize, const B: usize>(
    fs: Tmpfs<W, F, N, B>,
    next: Tmpfs<W, F, N, B>,
    id: WorldId,
    file: FileId,
) -> bool {
    &&& present(next, id, file)
    &&& !fs.worlds@[id.slot as int].files@[file.slot as int].live
    &&& file.generation == fs.worlds@[id.slot as int].files@[file.slot as int].generation + 1
}

impl<const F: usize, const B: usize> Arena<F, B> {
    #[verifier::type_invariant]
    pub(crate) open spec fn packed(self) -> bool {
        &&& self.used <= self.limit <= B
        &&& self.used == prefix(self.lengths@, F as int)
    }
}

pub(crate) open spec fn prefix(lengths: Seq<usize>, end: int) -> int
    decreases end,
{
    if end <= 0 { 0 } else { prefix(lengths, end - 1) + lengths[end - 1] }
}

pub(crate) proof fn lemma_empty(lengths: Seq<usize>, end: int)
    requires
        0 <= end <= lengths.len(),
        forall|i: int| 0 <= i < end ==> #[trigger] lengths[i] == 0,
    ensures
        prefix(lengths, end) == 0,
    decreases end,
{
    if end > 0 {
        lemma_empty(lengths, end - 1);
    }
}

pub(crate) proof fn lemma_fits(lengths: Seq<usize>, index: int, end: int)
    requires
        0 <= index < end <= lengths.len(),
    ensures
        0 <= prefix(lengths, index),
        prefix(lengths, index) + lengths[index] <= prefix(lengths, end),
    decreases end,
{
    if index + 1 < end {
        lemma_fits(lengths, index, end - 1);
    } else if index > 0 {
        lemma_fits(lengths, index - 1, index);
    }
}

pub(crate) proof fn lemma_resize(lengths: Seq<usize>, index: int, len: usize, end: int)
    requires
        0 <= index < lengths.len(),
        0 <= end <= lengths.len(),
    ensures
        prefix(lengths.update(index, len), end) ==
            prefix(lengths, end) + if index < end { len - lengths[index] } else { 0 },
    decreases end,
{
    if end > 0 {
        lemma_resize(lengths, index, len, end - 1);
    }
}

}
