#[cfg(verus_only)]
use vstd::arithmetic::div_mod::{lemma_fundamental_div_mod, lemma_mod_multiples_basic};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

#[verus_verify]
pub const BARS: usize = 6;
#[verus_verify]
const PAGE: u64 = 4096;
// One masked vector sends one message and one already on its way. More are writes a guest made its
// device aim at its own interrupt route.
#[verus_verify]
const UNTAKEN_LIMIT: u32 = 8;
// A run of the guest for each message takes longer than this rate allows, so only forged writes
// pass it.
#[verus_verify]
const WINDOW_NS: u64 = 100_000_000;
#[verus_verify]
const WINDOW_LIMIT: u32 = 25_000;

verus! {

// Every window of a size lies whole in the area, on whole pages, at a multiple of its size, and
// before every later one.
pub open spec fn placed(
    sizes: [u64; BARS],
    at: [u64; BARS],
    start: u64,
    bytes: u64,
    count: int,
) -> bool {
    &&& forall|i: int|
        0 <= i < count && #[trigger] sizes[i] != 0 ==> sizes[i] % 4096 == 0
            && at[i] % sizes[i] == 0 && start <= at[i] && at[i] + sizes[i] <= start + bytes
    &&& forall|i: int, j: int|
        0 <= i < j < count && #[trigger] sizes[i] != 0 && #[trigger] sizes[j] != 0 ==> at[i]
            + sizes[i] <= at[j]
}

// Lays out the memory windows of a device, of which an absent one has no size. Refuses one that is
// not whole pages, and more than `bytes` in all.
pub fn place(sizes: [u64; BARS], start: u64, bytes: u64) -> (answer: Option<[u64; BARS]>)
    ensures
        answer matches Some(at) ==> placed(sizes, at, start, bytes, BARS as int),
{
    let limit = start.checked_add(bytes)?;
    let mut at = [0; BARS];
    let mut end = start;
    let mut index = 0;
    while index < BARS
        invariant
            index <= BARS,
            limit == start + bytes,
            start <= end <= limit,
            placed(sizes, at, start, bytes, index as int),
            forall|i: int| 0 <= i < index && #[trigger] sizes[i] != 0 ==> at[i] + sizes[i] <= end,
        decreases BARS - index,
    {
        let size = sizes[index];
        if size != 0 {
            if !size.is_multiple_of(PAGE) {
                return None;
            }
            let past = end % size;
            let begin = if past == 0 {
                end
            } else {
                let begin = end.checked_add(size - past)?;
                proof {
                    let (end, size) = (end as int, size as int);
                    lemma_fundamental_div_mod(end, size);
                    lemma_mod_multiples_basic(end / size + 1, size);
                    assert(begin == (end / size + 1) * size) by (nonlinear_arith)
                        requires
                            begin == end + size - end % size,
                            end == size * (end / size) + end % size,
                    ;
                }
                begin
            };
            let after = begin.checked_add(size)?;
            if after > limit {
                return None;
            }
            at[index] = begin;
            end = after;
        }
        index += 1;
    }
    Some(at)
}

// The messages of a guest's device: those that no run of the guest has taken, and those of the
// window that began at `since`.
#[derive(Debug)]
pub struct Messages {
    untaken: u32,
    since: u64,
    recent: u32,
}

impl Messages {
    pub closed spec fn spec_untaken(self) -> u32 {
        self.untaken
    }

    pub closed spec fn spec_recent(self) -> u32 {
        self.recent
    }

    pub closed spec fn spec_since(self) -> u64 {
        self.since
    }

    pub const fn new(now_ns: u64) -> (fresh: Self)
        ensures
            fresh.spec_untaken() == 0,
            fresh.spec_recent() == 0,
            fresh.spec_since() == now_ns,
    {
        Self { untaken: 0, since: now_ns, recent: 0 }
    }

    // A run of the guest takes what waits. It does not give the device a new window.
    pub const fn take(&mut self)
        ensures
            final(self).spec_untaken() == 0,
            final(self).spec_recent() == old(self).spec_recent(),
            final(self).spec_since() == old(self).spec_since(),
    {
        self.untaken = 0;
    }

    #[must_use = "a refused message means the guest forges them"]
    pub const fn admit(&mut self, now_ns: u64) -> (admitted: bool)
        ensures
            admitted ==> final(self).spec_untaken() == old(self).spec_untaken() + 1 <= 8,
            admitted ==> final(self).spec_recent() <= 25_000,
            admitted ==> {
                ||| final(self).spec_since() == old(self).spec_since() && final(self).spec_recent()
                    == old(self).spec_recent() + 1
                ||| final(self).spec_since() == now_ns >= old(self).spec_since() + 100_000_000
                    && final(self).spec_recent() == 1
            },
    {
        if now_ns.saturating_sub(self.since) >= WINDOW_NS {
            self.since = now_ns;
            self.recent = 0;
        }
        self.untaken = self.untaken.saturating_add(1);
        self.recent = self.recent.saturating_add(1);
        self.untaken <= UNTAKEN_LIMIT && self.recent <= WINDOW_LIMIT
    }
}

} // verus!
