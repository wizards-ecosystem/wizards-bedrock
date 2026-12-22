use core::ops::Range;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::{Fault, GuestMemory};

#[verus_verify]
pub const MAX_SEGMENTS: usize = 34;

#[verus_verify]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Segment {
    pub address: u64,
    pub bytes: u32,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Buffers {
    segments: [Segment; MAX_SEGMENTS],
    count: usize,
    bytes: u32,
}

// Walks the part of a transfer that is left, one stretch of guest memory at a time.
#[verus_verify]
struct Cursor {
    start: u32,
    at: u32,
    end: u32,
    segment: usize,
    before: u32,
}

verus! {

pub open spec fn total(segments: Seq<Segment>) -> int
    decreases segments.len(),
{
    if segments.len() == 0 {
        0
    } else {
        total(segments.drop_last()) + segments.last().bytes
    }
}

// The guest address of one byte of the segments, counted from the first.
pub open spec fn place(segments: Seq<Segment>, offset: int) -> int
    decreases segments.len(),
{
    if segments.len() == 0 {
        0
    } else {
        let before = total(segments.drop_last());
        if offset >= before {
            segments.last().address + offset - before
        } else {
            place(segments.drop_last(), offset)
        }
    }
}

proof fn lemma_total_nonnegative(segments: Seq<Segment>)
    ensures
        total(segments) >= 0,
    decreases segments.len(),
{
    if segments.len() > 0 {
        lemma_total_nonnegative(segments.drop_last());
    }
}

proof fn lemma_prefix(segments: Seq<Segment>, index: int)
    requires
        0 <= index < segments.len(),
    ensures
        total(segments.take(index + 1)) == total(segments.take(index)) + segments[index].bytes,
{
    assert(segments.take(index + 1).drop_last() =~= segments.take(index));
}

proof fn lemma_place(segments: Seq<Segment>, index: int, offset: int)
    requires
        0 <= index < segments.len(),
        total(segments.take(index)) <= offset < total(segments.take(index + 1)),
    ensures
        place(segments, offset) == segments[index].address + offset - total(segments.take(index)),
        offset < total(segments),
    decreases segments.len(),
{
    let front = segments.drop_last();
    if index == segments.len() - 1 {
        assert(segments.take(index) =~= front);
        assert(segments.take(index + 1) =~= segments);
    } else {
        assert(front.take(index) =~= segments.take(index));
        assert(front.take(index + 1) =~= segments.take(index + 1));
        lemma_place(front, index, offset);
    }
}

pub open spec fn max(a: int, b: int) -> int {
    if a > b { a } else { b }
}

// `after` is `before` without its first `skipped` bytes.
spec fn shortened(before: Seq<Segment>, after: Seq<Segment>, skipped: int) -> bool {
    &&& before.len() == after.len()
    &&& forall|i: int| #![trigger after[i]] 0 <= i < before.len() ==> {
        let taken = max(0, if skipped - total(before.take(i)) < before[i].bytes {
            skipped - total(before.take(i))
        } else {
            before[i].bytes as int
        });
        after[i].address == before[i].address + taken && after[i].bytes == before[i].bytes - taken
    }
}

proof fn lemma_shortened(before: Seq<Segment>, after: Seq<Segment>, skipped: int)
    requires
        shortened(before, after, skipped),
        skipped >= 0,
    ensures
        total(after) == max(0, total(before) - skipped),
        forall|offset: int| 0 <= offset < total(after)
            ==> #[trigger] place(after, offset) == place(before, offset + skipped),
    decreases before.len(),
{
    if before.len() > 0 {
        let last = before.len() - 1;
        let (front, short) = (before.drop_last(), after.drop_last());
        assert forall|i: int| #![trigger short[i]] 0 <= i < front.len() implies {
            let taken = max(0, if skipped - total(front.take(i)) < front[i].bytes {
                skipped - total(front.take(i))
            } else {
                front[i].bytes as int
            });
            short[i].address == front[i].address + taken
                && short[i].bytes == front[i].bytes - taken
        } by {
            assert(front.take(i) =~= before.take(i));
            assert(short[i] == after[i]);
        }
        lemma_shortened(front, short, skipped);
        lemma_total_nonnegative(front);
        assert(before.take(last) =~= front);
        assert(after.last() == after[last]);
        assert forall|offset: int| 0 <= offset < total(after) implies #[trigger] place(after, offset)
            == place(before, offset + skipped) by {
            if offset < total(short) {
                assert(place(short, offset) == place(front, offset + skipped));
            }
        }
    }
}

proof fn lemma_cut(segments: Seq<Segment>, index: int)
    requires
        0 <= index < segments.len(),
        segments[index].bytes > 0,
        forall|i: int| index < i < segments.len() ==> (#[trigger] segments[i]).bytes == 0,
    ensures
        ({
            let cut = segments.update(index, Segment {
                bytes: (segments[index].bytes - 1) as u32,
                ..segments[index]
            });
            &&& total(cut) == total(segments) - 1
            &&& total(segments) > 0
            &&& place(segments, total(segments) - 1)
                == segments[index].address + segments[index].bytes - 1
            &&& forall|offset: int| 0 <= offset < total(cut)
                ==> #[trigger] place(cut, offset) == place(segments, offset)
        }),
    decreases segments.len(),
{
    let front = segments.drop_last();
    let shorter = Segment { bytes: (segments[index].bytes - 1) as u32, ..segments[index] };
    let cut = segments.update(index, shorter);
    lemma_total_nonnegative(front);
    if index == segments.len() - 1 {
        assert(cut.drop_last() =~= front);
        assert(cut.last() == shorter);
    } else {
        lemma_cut(front, index);
        assert(cut.drop_last() =~= front.update(index, shorter));
        assert(segments.last() == segments[segments.len() - 1]);
        assert(cut.last() == segments.last());
    }
    assert forall|offset: int| 0 <= offset < total(cut) implies #[trigger] place(cut, offset)
        == place(segments, offset) by {
        if index < segments.len() - 1 {
            assert(place(front.update(index, shorter), offset) == place(front, offset));
        }
    }
}

impl Buffers {
    pub closed spec fn list(self) -> Seq<Segment> {
        self.segments@.take(self.count as int)
    }

    pub closed spec fn wf(self) -> bool {
        &&& self.count <= MAX_SEGMENTS
        &&& total(self.list()) == self.bytes
        &&& forall|i: int| 0 <= i < self.count
            ==> (#[trigger] self.segments@[i]).address + self.segments@[i].bytes <= u64::MAX
    }

    pub closed spec fn len(self) -> u32 {
        self.bytes
    }

    // The guest address of byte `offset` of the transfer.
    pub open spec fn at(self, offset: int) -> int {
        place(self.list(), offset)
    }

    pub const fn empty() -> (r: Self)
        ensures
            r.wf(),
            r.len() == 0,
            r.list() == Seq::<Segment>::empty(),
    {
        let r = Self {
            segments: [Segment { address: 0, bytes: 0 }; MAX_SEGMENTS],
            count: 0,
            bytes: 0,
        };
        assert(r.list() =~= Seq::<Segment>::empty());
        r
    }

    pub const fn bytes(&self) -> (r: u32)
        ensures
            r == self.len(),
    {
        self.bytes
    }

    // Refuses a segment whose end or whose running total would not fit its integer.
    pub fn push(&mut self, segment: Segment) -> (r: Result<(), Fault>)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            r is Ok ==> final(self).list() == old(self).list().push(segment),
            r is Err ==> *final(self) == *old(self),
    {
        if self.count >= MAX_SEGMENTS
            || segment.address.checked_add(u64::from(segment.bytes)).is_none()
        {
            return Err(Fault);
        }
        let Some(bytes) = self.bytes.checked_add(segment.bytes) else {
            return Err(Fault);
        };
        self.segments[self.count] = segment;
        self.count += 1;
        self.bytes = bytes;
        proof {
            assert(self.list() =~= old(self).list().push(segment));
            assert(self.list().drop_last() =~= old(self).list());
        }
        Ok(())
    }

    pub fn skip(&mut self, bytes: u32)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            final(self).len() == max(0, old(self).len() - bytes),
            forall|offset: int| 0 <= offset < final(self).len()
                ==> #[trigger] final(self).at(offset) == old(self).at(offset + bytes),
    {
        let skipped = bytes.min(self.bytes);
        let mut left = skipped;
        let mut index = 0;
        proof {
            assert(self.list().take(0).len() == 0);
        }
        while index < self.count
            invariant
                old(self).wf(),
                index <= self.count == old(self).count,
                self.count <= MAX_SEGMENTS,
                self.bytes == old(self).bytes,
                skipped <= old(self).bytes,
                left == max(0, skipped - total(old(self).list().take(index as int))),
                forall|i: int| index <= i < self.count ==> self.segments@[i] == old(self).segments@[i],
                forall|i: int| #![trigger self.segments@[i]] 0 <= i < index ==> {
                    let before = old(self).list();
                    let taken = max(0, if skipped - total(before.take(i)) < before[i].bytes {
                        skipped - total(before.take(i))
                    } else {
                        before[i].bytes as int
                    });
                    self.segments@[i].address == before[i].address + taken
                        && self.segments@[i].bytes == before[i].bytes - taken
                },
            decreases self.count - index,
        {
            let segment = self.segments[index];
            let taken = left.min(segment.bytes);
            proof {
                lemma_prefix(old(self).list(), index as int);
                lemma_total_nonnegative(old(self).list().take(index as int));
                assert(segment == old(self).segments@[index as int]);
            }
            self.segments[index] = Segment {
                address: segment.address + u64::from(taken),
                bytes: segment.bytes - taken,
            };
            left -= taken;
            index += 1;
        }
        self.bytes -= skipped;
        proof {
            assert(shortened(old(self).list(), self.list(), skipped as int));
            lemma_shortened(old(self).list(), self.list(), skipped as int);
        };
    }

    pub fn pop_last_byte(&mut self) -> (r: Option<u64>)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            r is None ==> old(self).len() == 0 && *final(self) == *old(self),
            r matches Some(address) ==> {
                &&& old(self).len() > 0
                &&& address == old(self).at(old(self).len() - 1)
                &&& final(self).len() == old(self).len() - 1
                &&& forall|offset: int| 0 <= offset < final(self).len()
                    ==> #[trigger] final(self).at(offset) == old(self).at(offset)
            },
    {
        let mut index = self.count;
        proof {
            assert(self.list().take(self.count as int) =~= self.list());
        }
        while index > 0
            invariant
                self.wf(),
                *self == *old(self),
                index <= self.count,
                total(self.list().take(index as int)) == self.bytes,
                forall|i: int| index <= i < self.count ==> (#[trigger] self.list()[i]).bytes == 0,
            decreases index,
        {
            index -= 1;
            let segment = self.segments[index];
            proof {
                lemma_prefix(self.list(), index as int);
                lemma_total_nonnegative(self.list().take(index as int));
                assert(self.list()[index as int] == segment);
            }
            if segment.bytes > 0 {
                let bytes = segment.bytes - 1;
                self.segments[index] = Segment { address: segment.address, bytes };
                self.bytes -= 1;
                proof {
                    lemma_cut(old(self).list(), index as int);
                    assert(self.list() =~= old(self).list().update(index as int, Segment {
                        address: segment.address,
                        bytes,
                    }));
                }
                return Some(segment.address + u64::from(bytes));
            }
        }
        None
    }

    fn cursor(&self, start: u32, bytes: usize) -> (r: Result<Cursor, Fault>)
        requires
            self.wf(),
        ensures
            r is Ok <==> start + bytes <= self.len(),
            r matches Ok(cursor) ==> {
                &&& cursor.wf(*self)
                &&& cursor.start == start
                &&& cursor.at == start
                &&& cursor.end == start + bytes
            },
    {
        if bytes > (self.bytes as usize) || start > self.bytes - bytes as u32 {
            return Err(Fault);
        }
        assert(self.list().take(0).len() == 0);
        Ok(Cursor { start, at: start, end: start + bytes as u32, segment: 0, before: 0 })
    }
}

impl Cursor {
    spec fn wf(self, buffers: Buffers) -> bool {
        &&& buffers.wf()
        &&& self.segment <= buffers.count
        &&& self.before == total(buffers.list().take(self.segment as int))
        &&& self.before <= self.at
        &&& self.start <= self.at <= self.end <= buffers.len()
    }

    // The next stretch of guest memory and the part of the caller's bytes it holds.
    fn next(&mut self, buffers: &Buffers) -> (r: Option<(u64, Range<usize>)>)
        requires
            old(self).wf(*buffers),
        ensures
            final(self).wf(*buffers),
            final(self).start == old(self).start,
            final(self).end == old(self).end,
            r is None ==> old(self).at == old(self).end && final(self).at == old(self).at,
            r matches Some((address, range)) ==> {
                &&& range.start == old(self).at - old(self).start
                &&& range.end == final(self).at - old(self).start
                &&& range.start < range.end
                &&& address + (range.end - range.start) <= u64::MAX
                &&& forall|offset: int| old(self).at <= offset < final(self).at
                    ==> #[trigger] buffers.at(offset) == address + offset - old(self).at
            },
    {
        if self.at == self.end {
            return None;
        }
        while self.segment < buffers.count
            invariant
                self.wf(*buffers),
                self.at < self.end,
                self.at == old(self).at,
                self.start == old(self).start,
                self.end == old(self).end,
            decreases buffers.count - self.segment,
        {
            let segment = buffers.segments[self.segment];
            proof {
                lemma_prefix(buffers.list(), self.segment as int);
                lemma_prefix_bounded(buffers.list(), self.segment + 1);
                assert(buffers.list()[self.segment as int] == segment);
            }
            let after = self.before + segment.bytes;
            if self.at < after {
                let stop = self.end.min(after);
                let address = segment.address + u64::from(self.at - self.before);
                let range = (self.at - self.start) as usize..(stop - self.start) as usize;
                proof {
                    assert forall|offset: int| self.at <= offset < stop implies
                        #[trigger] buffers.at(offset) == address + offset - self.at by {
                        lemma_place(buffers.list(), self.segment as int, offset);
                    }
                }
                self.at = stop;
                return Some((address, range));
            }
            self.segment += 1;
            self.before = after;
        }
        proof {
            assert(buffers.list().take(buffers.count as int) =~= buffers.list());
        }
        None
    }
}

proof fn lemma_prefix_bounded(segments: Seq<Segment>, index: int)
    requires
        0 <= index <= segments.len(),
    ensures
        total(segments.take(index)) <= total(segments),
    decreases segments.len() - index,
{
    if index < segments.len() {
        lemma_prefix(segments, index);
        lemma_prefix_bounded(segments, index + 1);
    } else {
        assert(segments.take(index) =~= segments);
    }
}

impl Buffers {
    pub fn read(&self, memory: &impl GuestMemory, offset: u32, into: &mut [u8]) -> (r: Result<
        (),
        Fault,
    >)
        requires
            self.wf(),
        ensures
            final(into).len() == old(into).len(),
            r is Ok ==> offset + old(into).len() <= self.len(),
    {
        let mut cursor = self.cursor(offset, into.len())?;
        while let Some((address, range)) = cursor.next(self)
            invariant
                cursor.wf(*self),
                cursor.start == offset,
                cursor.end == offset + into.len(),
                into.len() == old(into).len(),
            decreases cursor.end - cursor.at,
        {
            memory.read(address, &mut into[range])?;
        }
        Ok(())
    }

    pub fn write(&self, memory: &mut impl GuestMemory, offset: u32, bytes: &[u8]) -> (r: Result<
        (),
        Fault,
    >)
        requires
            self.wf(),
        ensures
            r is Ok ==> offset + bytes.len() <= self.len(),
    {
        let mut cursor = self.cursor(offset, bytes.len())?;
        while let Some((address, range)) = cursor.next(self)
            invariant
                cursor.wf(*self),
                cursor.start == offset,
                cursor.end == offset + bytes.len(),
            decreases cursor.end - cursor.at,
        {
            memory.write(address, &bytes[range])?;
        }
        Ok(())
    }
}

} // verus!
