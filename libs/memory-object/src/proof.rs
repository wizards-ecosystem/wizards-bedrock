#[cfg(verus_only)]
use crate::archive::{PAGE, Source};
#[cfg(verus_only)]
use crate::snapshot::PageSource;
#[cfg(verus_only)]
use crate::snapshot::{Access, CHUNK, Origin, Restore};
use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

verus! {

pub open spec fn mapped_page_first(source: PageSource) -> int {
    match source {
        PageSource::Object(first) | PageSource::Alias(first) => first as int,
        PageSource::Private => 0,
    }
}

pub open spec fn mapped_page_admitted(
    source: PageSource,
    address: u64,
    extent: crate::Extent,
    available: u32,
) -> bool {
    &&& (address as int) % (PAGE as int) == 0
    &&& (extent.spec_first() as int) <= (address as int) / (PAGE as int)
    &&& (address as int) / (PAGE as int) < extent.spec_end()
    &&& mapped_page_first(source) + (address as int) / (PAGE as int)
        - (extent.spec_first() as int) < available as int
}

pub open spec fn mapped_page_offset(
    source: PageSource,
    address: u64,
    extent: crate::Extent,
    available: u32,
    offset: u64,
) -> bool {
    &&& mapped_page_admitted(source, address, extent, available)
    &&& offset as int == (mapped_page_first(source) + (address as int) / (PAGE as int)
        - (extent.spec_first() as int)) * (PAGE as int)
    &&& (offset as int) % (PAGE as int) == 0
    &&& (offset as int) + (PAGE as int) <= (available as int) * (PAGE as int)
}

pub open spec fn mask_limit(i: int) -> int {
    (1u64 << (i as u64)) as int
}

pub(crate) proof fn lemma_mask_limit(i: u64)
    requires i < 62,
    ensures
        mask_limit(i + 1) == 2 * mask_limit(i as int),
        mask_limit(i + 1) <= u64::MAX,
{
    assert((1u64 << (i + 1)) == 2 * (1u64 << i)) by (bit_vector)
        requires i < 62;
}

pub open spec fn zero_line() -> Seq<u8> {
    Seq::new(64, |_: int| 0u8)
}

pub open spec fn join_lines(prefix: Option<Seq<u8>>, suffix: Seq<u8>) -> Option<Seq<u8>> {
    match prefix {
        Some(bytes) => Some(bytes + suffix),
        None => None,
    }
}

pub(crate) proof fn lemma_join_lines(prefix: Option<Seq<u8>>, line: Seq<u8>, suffix: Seq<u8>)
    ensures join_lines(join_lines(prefix, line), suffix) == join_lines(prefix, line + suffix),
{
    if let Some(bytes) = prefix {
        assert((bytes + line) + suffix =~= bytes + (line + suffix));
    }
}

pub open spec fn expand_lines(mask: int, data: Seq<u8>, lines: int) -> Option<Seq<u8>>
    decreases lines,
{
    if lines <= 0 {
        if mask == 0 && data.len() == 0 { Some(seq![]) } else { None }
    } else if mask % 2 == 1 {
        join_lines(expand_lines(mask / 2, data, lines - 1), zero_line())
    } else if data.len() < 64 {
        None
    } else {
        let cut = data.len() - 64;
        join_lines(expand_lines(mask / 2, data.take(cut), lines - 1), data.skip(cut))
    }
}

pub(crate) proof fn lemma_dense_lines(data: Seq<u8>, lines: int)
    requires
        0 <= lines,
        data.len() == 64 * lines,
    ensures
        expand_lines(0, data, lines) == Some(data),
    decreases lines,
{
    if lines > 0 {
        let cut = data.len() - 64;
        lemma_dense_lines(data.take(cut), lines - 1);
        assert(data.take(cut) + data.skip(cut) =~= data);
    } else {
        assert(data =~= seq![]);
    }
}

impl crate::archive::Dictionary {
    pub open(crate) spec fn view(&self) -> Seq<u64> {
        self.slots@
    }
}

pub open spec fn page_bytes(parts: &[&[u8]; 3]) -> Seq<u8> {
    parts[0]@ + parts[1]@ + parts[2]@
}

pub open spec fn zero_page(parts: &[&[u8]; 3]) -> bool {
    &&& page_bytes(parts).len() == PAGE
    &&& forall|i: int| 0 <= i < PAGE ==> #[trigger] page_bytes(parts)[i] == 0
}

pub open spec fn page_step(
    before: Seq<u64>,
    tag: u32,
    at: u64,
    limit: u64,
) -> Option<(Source, Seq<u64>)> {
    if at < 4 || at > limit || before.len() != 448 {
        None
    } else if tag == 0 {
        Some((Source::Zero, before))
    } else if 1 <= tag <= 448 {
        let previous = before[tag - 1];
        if 4 <= previous && previous + PAGE <= at - 4 {
            Some((Source::Previous(previous), before))
        } else {
            None
        }
    } else if 0x8000_0001 <= tag <= 0x8000_01c0 && at + PAGE <= limit {
        Some((Source::Literal, before.update(tag - 0x8000_0001, at)))
    } else {
        None
    }
}

pub proof fn lemma_reference_requires_complete_literal(
    before: Seq<u64>,
    tag: u32,
    at: u64,
    limit: u64,
)
    requires
        before.len() == 448,
        1 <= tag <= 448,
        before[tag - 1] < 4 || before[tag - 1] + PAGE > at - 4,
    ensures
        page_step(before, tag, at, limit).is_none(),
{
}

pub proof fn lemma_page_step_after_compaction(
    before: Seq<u64>,
    tag: u32,
    at: u64,
    estimate: u64,
    written: u64,
    source: Source,
    after: Seq<u64>,
)
    requires
        page_step(before, tag, at, estimate) == Some((source, after)),
        at <= written <= estimate,
        source == Source::Literal ==> at + PAGE <= written,
    ensures
        page_step(before, tag, at, written) == Some((source, after)),
{
}

impl crate::snapshot::Sealed {
    #[verifier::type_invariant]
    pub(crate) open spec fn immutable(self) -> bool {
        self.0 != crate::ObjectState::Writable
    }

    pub open(crate) spec fn spec_state(self) -> crate::ObjectState {
        self.0
    }
}

impl crate::snapshot::Comparison {
    #[verifier::type_invariant]
    pub(crate) open spec fn aligned_prefix(&self) -> bool {
        &&& 0 < self.limit() <= u64::MAX
        &&& self.position() <= self.limit()
    }

    pub open(crate) spec fn position(&self) -> int {
        self.consumed * CHUNK
    }

    pub open(crate) spec fn limit(&self) -> int {
        self.chunks * CHUNK
    }

    pub open spec fn matched(&self, a: Seq<u8>, b: Seq<u8>) -> bool {
        &&& a.len() == self.limit()
        &&& b.len() == self.limit()
        &&& a.take(self.position()) == b.take(self.position())
    }
}

pub(crate) proof fn lemma_extend_match(
    before: crate::snapshot::Comparison,
    after: crate::snapshot::Comparison,
)
    requires
        before.limit() == after.limit(),
        before.position() + CHUNK == after.position(),
        after.position() <= after.limit(),
    ensures
        forall|a: Seq<u8>, b: Seq<u8>| #[trigger] before.matched(a, b)
            && a.subrange(before.position(), after.position())
                == b.subrange(before.position(), after.position())
            ==> after.matched(a, b),
{
    let start = before.position();
    let end = after.position();
    assert forall|a: Seq<u8>, b: Seq<u8>| #[trigger] before.matched(a, b)
        && a.subrange(start, end) == b.subrange(start, end) implies after.matched(a, b) by {
        assert(a.take(end) =~= a.take(start) + a.subrange(start, end));
        assert(b.take(end) =~= b.take(start) + b.subrange(start, end));
    }
}

pub open spec fn differing_bytes(a: Seq<u8>, b: Seq<u8>, end: int) -> int
    decreases end,
{
    if 0 < end <= a.len() && end <= b.len() {
        differing_bytes(a, b, end - 1) + if a[end - 1] == b[end - 1] { 0int } else { 1int }
    } else {
        0
    }
}

pub open spec fn difference_prefix(
    a: Seq<u8>,
    b: Seq<u8>,
    end: int,
    count: usize,
    first: usize,
) -> bool {
    &&& a.len() == PAGE && b.len() == PAGE && 0 <= end <= PAGE
    &&& count == differing_bytes(a, b, end)
    &&& (count == 0 <==> first == PAGE)
    &&& count > 0 ==> first < end && a[first as int] != b[first as int]
    &&& forall|j: int| 0 <= j < end && j < first ==> #[trigger] a[j] == b[j]
}

impl crate::snapshot::PageDiff {
    #[verifier::type_invariant]
    pub(crate) open spec fn bounded_difference(&self) -> bool {
        &&& self.count <= self.position() <= PAGE
        &&& if self.count == 0 { self.first == PAGE } else { self.first < self.position() }
    }

    pub open(crate) spec fn position(&self) -> int {
        self.chunks * CHUNK
    }

    pub open(crate) spec fn measured(&self, a: Seq<u8>, b: Seq<u8>) -> bool {
        difference_prefix(a, b, self.position(), self.count, self.first)
    }
}

pub(crate) proof fn lemma_difference_byte(
    a: Seq<u8>,
    b: Seq<u8>,
    at: int,
    count: usize,
    first: usize,
    next_count: usize,
    next_first: usize,
)
    requires
        difference_prefix(a, b, at, count, first),
        at < PAGE,
        next_count == count + if a[at] == b[at] { 0int } else { 1int },
        next_first == if count == 0 && a[at] != b[at] { at } else { first as int },
    ensures
        difference_prefix(a, b, at + 1, next_count, next_first),
{
    assert forall|j: int| 0 <= j < at + 1 && j < next_first implies
        #[trigger] a[j] == b[j] by {
        if j != at {
            assert(j < first);
        }
    }
}

pub open spec fn snapshot_mapping(
    state: crate::ObjectState,
    access: Access,
    first: u32,
    pages: u64,
    available: u32,
) -> bool {
    &&& 0 < pages
    &&& first + pages <= available
    &&& access == Access::Write ==> state == crate::ObjectState::Writable
    &&& access == Access::Execute ==> state == crate::ObjectState::SealedExec
}

pub open spec fn snapshot_seal(origin: Origin) -> crate::ObjectState {
    if origin == Origin::Object(crate::ObjectState::SealedExec) {
        crate::ObjectState::SealedExec
    } else {
        crate::ObjectState::SealedRead
    }
}

pub open spec fn restorable_mapping(
    origin: Origin,
    stored: crate::ObjectState,
    access: Access,
    first: u32,
    pages: u64,
    available: u32,
) -> bool {
    &&& stored == snapshot_seal(origin)
    &&& match origin {
        Origin::Object(state) => snapshot_mapping(state, access, first, pages, available),
        Origin::Initializer => first == 0 && pages == 1 && available == 1 && access == Access::Write,
    }
}

pub open spec fn restore_is_private_or_sealed(
    origin: Origin,
    stored: crate::ObjectState,
    access: Access,
    colours_match: bool,
    plan: Restore,
) -> bool {
    &&& stored != crate::ObjectState::Writable
    &&& match plan {
        Restore::ShareRead => colours_match && access == Access::Read
            && origin == Origin::Object(stored)
            && stored == crate::ObjectState::SealedRead,
        Restore::CopyOnWrite => colours_match && origin == Origin::Initializer
            && stored == crate::ObjectState::SealedRead && access == Access::Write,
        Restore::Copy(state) => {
            &&& origin == Origin::Object(state)
                || (origin == Origin::Initializer && state == crate::ObjectState::Writable)
            &&& !colours_match || origin == Origin::Object(crate::ObjectState::Writable)
                || origin == Origin::Object(crate::ObjectState::SealedExec)
            &&& access == Access::Write ==> state == crate::ObjectState::Writable
            &&& access == Access::Execute ==> state == crate::ObjectState::SealedExec
        },
    }
}

pub open spec fn hot(word: u64, bit: u64) -> bool {
    word & (1u64 << bit) != 0
}

pub(crate) proof fn lemma_mark_page(word: u64, offset: u64)
    requires
        offset < 64,
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] hot(word | (1u64 << offset), bit)
            == (bit == offset || hot(word, bit)),
{
    assert forall|bit: u64| bit < 64 implies #[trigger] hot(word | (1u64 << offset), bit)
        == (bit == offset || hot(word, bit)) by {
        assert(hot(word | (1u64 << offset), bit) == (bit == offset || hot(word, bit)))
            by (bit_vector)
            requires
                offset < 64,
                bit < 64,
        ;
    }
}

pub(crate) proof fn lemma_working_tail(word: u64, pages: u64)
    requires
        pages < 64,
    ensures
        word >> pages == 0 ==> forall|bit: u64| bit < 64 && #[trigger] hot(word, bit)
            ==> bit < pages,
{
    assert forall|bit: u64| bit < 64 && #[trigger] hot(word, bit) && word >> pages == 0
        implies bit < pages by {
        assert(hot(word, bit) && word >> pages == 0 ==> bit < pages) by (bit_vector)
            requires
                pages < 64,
                bit < 64,
        ;
    }
}

pub open spec fn state_moves_only_to_sealed(
    before: crate::ObjectState,
    after: crate::ObjectState,
) -> bool {
    before == after || (before == crate::ObjectState::Writable && after
        != crate::ObjectState::Writable)
}

pub open spec fn state_code(state: crate::ObjectState) -> u64 {
    match state {
        crate::ObjectState::Writable => 0,
        crate::ObjectState::SealedRead => 1,
        crate::ObjectState::SealedExec => 2,
    }
}

pub open spec fn sealed_as(seal: crate::Seal) -> crate::ObjectState {
    match seal {
        crate::Seal::Read => crate::ObjectState::SealedRead,
        crate::Seal::Execute => crate::ObjectState::SealedExec,
    }
}

impl crate::StateWord {
    pub open(crate) spec fn spec_state(self) -> crate::ObjectState {
        self.state
    }

    pub open(crate) spec fn spec_writers(self) -> u32 {
        self.writers
    }

    pub open(crate) spec fn spec_bits(self) -> u64 {
        ((self.writers as u64) << 2u32) | state_code(self.state)
    }
}

pub open spec fn seal_admitted(word: crate::StateWord) -> bool {
    word.spec_state() == crate::ObjectState::Writable && word.spec_writers() == 0
}

pub(crate) proof fn lemma_state_word_packs(writers: u64, code: u64)
    requires
        writers <= 0xffff_ffff,
        code <= 2,
    ensures
        ((writers << 2u32) | code) >> 34u32 == 0,
        ((writers << 2u32) | code) & 3 == code,
        ((writers << 2u32) | code) >> 2u32 == writers,
{
    assert(((writers << 2u32) | code) >> 34u32 == 0 && ((writers << 2u32) | code) & 3 == code
        && ((writers << 2u32) | code) >> 2u32 == writers) by (bit_vector)
        requires
            writers <= 0xffff_ffff,
            code <= 2,
    ;
}

pub(crate) proof fn lemma_state_word_unpacks(bits: u64)
    requires
        bits >> 34u32 == 0,
    ensures
        bits >> 2u32 <= 0xffff_ffff,
        ((bits >> 2u32) << 2u32) | (bits & 3) == bits,
{
    assert(bits >> 2u32 <= 0xffff_ffff && ((bits >> 2u32) << 2u32) | (bits & 3) == bits)
        by (bit_vector)
        requires
            bits >> 34u32 == 0,
    ;
}

impl crate::Quota {
    #[verifier::type_invariant]
    pub(crate) open spec fn charged_within_limit(self) -> bool {
        self.used <= self.limit
    }

    pub open(crate) spec fn spec_limit(self) -> u32 {
        self.limit
    }

    pub open(crate) spec fn spec_used(self) -> u32 {
        self.used
    }

    pub open(crate) spec fn spec_bits(self) -> u64 {
        ((self.limit as u64) << 32u32) | (self.used as u64)
    }
}

pub open spec fn quota_covers(quota: crate::Quota, pages: u32) -> bool {
    quota.spec_used() + pages <= quota.spec_limit()
}

pub(crate) proof fn lemma_quota_packs(limit: u64, used: u64)
    requires
        limit <= 0xffff_ffff,
        used <= 0xffff_ffff,
    ensures
        ((limit << 32u32) | used) >> 32u32 == limit,
        ((limit << 32u32) | used) & 0xffff_ffff == used,
{
    assert(((limit << 32u32) | used) >> 32u32 == limit && ((limit << 32u32) | used) & 0xffff_ffff
        == used) by (bit_vector)
        requires
            limit <= 0xffff_ffff,
            used <= 0xffff_ffff,
    ;
}

pub(crate) proof fn lemma_quota_unpacks(bits: u64)
    ensures
        bits >> 32u32 <= 0xffff_ffff,
        bits & 0xffff_ffff <= 0xffff_ffff,
        ((bits >> 32u32) << 32u32) | (bits & 0xffff_ffff) == bits,
{
    assert(bits >> 32u32 <= 0xffff_ffff && bits & 0xffff_ffff <= 0xffff_ffff && ((bits >> 32u32)
        << 32u32) | (bits & 0xffff_ffff) == bits) by (bit_vector);
}

impl crate::Extent {
    #[verifier::type_invariant]
    pub(crate) open spec fn nonempty_in_range(self) -> bool {
        extent_valid(self)
    }

    pub open(crate) spec fn spec_first(self) -> u64 {
        self.first
    }

    pub open(crate) spec fn spec_pages(self) -> u64 {
        self.pages
    }

    pub open(crate) spec fn spec_end(self) -> int {
        self.first + self.pages
    }
}

pub open spec fn extent_valid(extent: crate::Extent) -> bool {
    extent.spec_pages() > 0 && extent.spec_end() <= u64::MAX
}

pub open spec fn extents_overlap(a: crate::Extent, b: crate::Extent) -> bool {
    a.spec_first() < b.spec_end() && b.spec_first() < a.spec_end()
}

pub open spec fn extent_contains(outer: crate::Extent, inner: crate::Extent) -> bool {
    outer.spec_first() <= inner.spec_first() && inner.spec_end() <= outer.spec_end()
}

impl<T> crate::Records<T> {
    #[verifier::type_invariant]
    pub(crate) open spec fn held_below_count(self) -> bool {
        &&& self.count <= crate::RECORDS
        &&& forall|i: int| 0 <= i < self.count ==> #[trigger] self.entries@[i] is Some
        &&& forall|i: int| self.count <= i < crate::RECORDS ==> #[trigger] self.entries@[i] is None
        &&& records_sorted_and_disjoint(self.spec_records())
    }

    pub open(crate) spec fn spec_records(self) -> Seq<crate::Record<T>> {
        records_in(self.entries, self.count)
    }
}

pub open(crate) spec fn records_in<T>(
    entries: [Option<crate::Record<T>>; crate::RECORDS],
    count: usize,
) -> Seq<crate::Record<T>> {
    Seq::new(count as nat, |i: int| entries@[i]->Some_0)
}

pub open spec fn records_sorted_and_disjoint<T>(records: Seq<crate::Record<T>>) -> bool {
    &&& forall|i: int| 0 <= i < records.len() ==> extent_valid(#[trigger] records[i].extent)
    &&& forall|i: int, j: int|
        0 <= i < j < records.len() ==> (#[trigger] records[i]).extent.spec_end() <= (
        #[trigger] records[j]).extent.spec_first()
}

pub open spec fn free_in<T>(records: Seq<crate::Record<T>>, extent: crate::Extent) -> bool {
    forall|i: int| 0 <= i < records.len() ==> !extents_overlap(#[trigger] records[i].extent, extent)
}

pub open spec fn found_covers<T>(
    records: Seq<crate::Record<T>>,
    record: crate::Record<T>,
    extent: crate::Extent,
) -> bool {
    extent_contains(record.extent, extent) && exists|i: int|
        0 <= i < records.len() && #[trigger] records[i] == record
}

pub open spec fn none_covers<T>(records: Seq<crate::Record<T>>, extent: crate::Extent) -> bool {
    forall|i: int|
        0 <= i < records.len() ==> !extent_contains(#[trigger] records[i].extent, extent)
}

pub open spec fn none_maps<T: crate::Backed>(
    records: Seq<crate::Record<T>>,
    object: u64,
    before: int,
) -> bool {
    forall|i: int| 0 <= i < before && i < records.len()
        ==> (#[trigger] records[i]).value.backing() != Some(object)
}

pub open spec fn placed_free<T>(
    records: Seq<crate::Record<T>>,
    range: crate::Extent,
    pages: u64,
    align: u64,
    start: u64,
) -> bool {
    &&& align > 0
    &&& start % align == 0
    &&& range.spec_first() <= start
    &&& start + pages <= range.spec_end()
    &&& forall|i: int|
        0 <= i < records.len() ==> (#[trigger] records[i]).extent.spec_end() <= start || start
            + pages <= records[i].extent.spec_first()
}

pub open(crate) spec fn carved<T>(
    records: Seq<crate::Record<T>>,
    at: int,
    extent: crate::Extent,
    value: T,
) -> Seq<crate::Record<T>> {
    records.subrange(0, at) + carved_pieces(records[at], extent, value) + records.subrange(
        at + 1,
        records.len() as int,
    )
}

pub open(crate) spec fn carved_pieces<T>(
    outer: crate::Record<T>,
    extent: crate::Extent,
    value: T,
) -> Seq<crate::Record<T>> {
    let left = crate::Record {
        extent: crate::Extent {
            first: outer.extent.first,
            pages: (extent.first - outer.extent.first) as u64,
        },
        value: outer.value,
    };
    let middle = crate::Record { extent, value };
    let right = crate::Record {
        extent: crate::Extent {
            first: extent.spec_end() as u64,
            pages: (outer.extent.spec_end() - extent.spec_end()) as u64,
        },
        value: outer.value,
    };
    let has_left = outer.extent.spec_first() < extent.spec_first();
    let has_right = extent.spec_end() < outer.extent.spec_end();
    if has_left && has_right {
        seq![left, middle, right]
    } else if has_left {
        seq![left, middle]
    } else if has_right {
        seq![middle, right]
    } else {
        seq![middle]
    }
}

pub(crate) proof fn lemma_sorted_after<T>(records: Seq<crate::Record<T>>, at: int)
    requires
        records_sorted_and_disjoint(records),
        0 <= at < records.len(),
    ensures
        forall|j: int|
            at < j < records.len() ==> records[at].extent.spec_end() <= (
            #[trigger] records[j]).extent.spec_first() && records[at].extent.spec_first()
                < records[j].extent.spec_first(),
{
    assert(extent_valid(records[at].extent));
}

pub(crate) proof fn lemma_inserted_sorted<T>(
    records: Seq<crate::Record<T>>,
    at: int,
    record: crate::Record<T>,
)
    requires
        records_sorted_and_disjoint(records),
        0 <= at <= records.len(),
        extent_valid(record.extent),
        free_in(records, record.extent),
        forall|i: int|
            0 <= i < at ==> (#[trigger] records[i]).extent.spec_first()
                <= record.extent.spec_first(),
        forall|i: int|
            at <= i < records.len() ==> (#[trigger] records[i]).extent.spec_first()
                > record.extent.spec_first(),
    ensures
        records_sorted_and_disjoint(records.insert(at, record)),
{
    assert forall|i: int| 0 <= i < at implies (#[trigger] records[i]).extent.spec_end()
        <= record.extent.spec_first() by {
        assert(!extents_overlap(records[i].extent, record.extent));
    }
    assert forall|i: int| at <= i < records.len() implies record.extent.spec_end() <= (
    #[trigger] records[i]).extent.spec_first() by {
        assert(!extents_overlap(records[i].extent, record.extent));
        assert(extent_valid(records[i].extent));
    }
    let inserted = records.insert(at, record);
    assert forall|i: int, j: int| 0 <= i < j < inserted.len() implies (
    #[trigger] inserted[i]).extent.spec_end() <= (#[trigger] inserted[j]).extent.spec_first() by {
        if j < at {
            assert(records[i].extent.spec_end() <= records[j].extent.spec_first());
        } else if j == at {
            assert(records[i].extent.spec_end() <= record.extent.spec_first());
        } else if i < at {
            assert(records[i].extent.spec_end() <= records[j - 1].extent.spec_first());
        } else if i == at {
            assert(record.extent.spec_end() <= records[j - 1].extent.spec_first());
        } else {
            assert(records[i - 1].extent.spec_end() <= records[j - 1].extent.spec_first());
        }
    }
    assert forall|i: int| 0 <= i < inserted.len() implies extent_valid(
        #[trigger] inserted[i].extent,
    ) by {
        if i < at {
            assert(extent_valid(records[i].extent));
        } else if i > at {
            assert(extent_valid(records[i - 1].extent));
        }
    }
}

pub(crate) proof fn lemma_removed_sorted<T>(records: Seq<crate::Record<T>>, at: int)
    requires
        records_sorted_and_disjoint(records),
        0 <= at < records.len(),
    ensures
        records_sorted_and_disjoint(records.remove(at)),
{
    let removed = records.remove(at);
    assert forall|i: int, j: int| 0 <= i < j < removed.len() implies (
    #[trigger] removed[i]).extent.spec_end() <= (#[trigger] removed[j]).extent.spec_first() by {
        let si = if i < at { i } else { i + 1 };
        let sj = if j < at { j } else { j + 1 };
        assert(records[si].extent.spec_end() <= records[sj].extent.spec_first());
    }
    assert forall|i: int| 0 <= i < removed.len() implies extent_valid(
        #[trigger] removed[i].extent,
    ) by {
        let si = if i < at { i } else { i + 1 };
        assert(extent_valid(records[si].extent));
    }
}

pub(crate) proof fn lemma_carved_sorted<T>(
    records: Seq<crate::Record<T>>,
    at: int,
    extent: crate::Extent,
    value: T,
)
    requires
        records_sorted_and_disjoint(records),
        0 <= at < records.len(),
        extent_valid(extent),
        extent_contains(records[at].extent, extent),
    ensures
        records_sorted_and_disjoint(carved(records, at, extent, value)),
{
    let outer = records[at];
    assert(extent_valid(outer.extent));
    let pieces = carved_pieces(outer, extent, value);
    lemma_carved_pieces(outer, extent, value);
    lemma_carved_index(records, at, extent, value);
    let carved = carved(records, at, extent, value);
    let shift = pieces.len() - 1;
    assert forall|i: int, j: int| 0 <= i < j < carved.len() implies (
    #[trigger] carved[i]).extent.spec_end() <= (#[trigger] carved[j]).extent.spec_first() by {
        if j < at {
            assert(records[i].extent.spec_end() <= records[j].extent.spec_first());
        } else if i < at && j < at + pieces.len() {
            assert(records[i].extent.spec_end() <= outer.extent.spec_first());
            assert(outer.extent.spec_first() <= pieces[j - at].extent.spec_first());
        } else if i < at {
            assert(records[i].extent.spec_end() <= records[j - shift].extent.spec_first());
        } else if i < at + pieces.len() && j < at + pieces.len() {
            assert(pieces[i - at].extent.spec_end() <= pieces[j - at].extent.spec_first());
        } else if i < at + pieces.len() {
            assert(pieces[i - at].extent.spec_end() <= outer.extent.spec_end());
            assert(outer.extent.spec_end() <= records[j - shift].extent.spec_first());
        } else {
            assert(records[i - shift].extent.spec_end() <= records[j
                - shift].extent.spec_first());
        }
    }
    assert forall|i: int| 0 <= i < carved.len() implies extent_valid(
        #[trigger] carved[i].extent,
    ) by {
        if i < at {
            assert(extent_valid(records[i].extent));
        } else if i < at + pieces.len() {
            assert(extent_valid(pieces[i - at].extent));
        } else {
            assert(extent_valid(records[i - shift].extent));
        }
    }
}

pub(crate) proof fn lemma_carved_index<T>(
    records: Seq<crate::Record<T>>,
    at: int,
    extent: crate::Extent,
    value: T,
)
    requires
        0 <= at < records.len(),
    ensures
        carved(records, at, extent, value).len() == records.len() - 1 + carved_pieces(
            records[at],
            extent,
            value,
        ).len(),
        forall|k: int|
            0 <= k < carved(records, at, extent, value).len() ==> #[trigger] carved(
                records,
                at,
                extent,
                value,
            )[k] == if k < at {
                records[k]
            } else if k < at + carved_pieces(records[at], extent, value).len() {
                carved_pieces(records[at], extent, value)[k - at]
            } else {
                records[k - carved_pieces(records[at], extent, value).len() + 1]
            },
{
}

pub(crate) proof fn lemma_carved_pieces<T>(outer: crate::Record<T>, extent: crate::Extent, value: T)
    requires
        extent_valid(outer.extent),
        extent_valid(extent),
        extent_contains(outer.extent, extent),
    ensures
        records_sorted_and_disjoint(carved_pieces(outer, extent, value)),
        1 <= carved_pieces(outer, extent, value).len() <= 3,
        forall|k: int|
            0 <= k < carved_pieces(outer, extent, value).len() ==> outer.extent.spec_first() <= (
            #[trigger] carved_pieces(outer, extent, value)[k]).extent.spec_first()
                && carved_pieces(outer, extent, value)[k].extent.spec_end()
                <= outer.extent.spec_end(),
{
    let pieces = carved_pieces(outer, extent, value);
    assert forall|i: int, j: int| 0 <= i < j < pieces.len() implies (
    #[trigger] pieces[i]).extent.spec_end() <= (#[trigger] pieces[j]).extent.spec_first() by {}
}

impl crate::MapperSlot {
    pub open(crate) spec fn spec_state(self) -> crate::MapperState {
        self.state
    }

    pub open(crate) spec fn spec_generation(self) -> u32 {
        self.generation
    }
}

pub open spec fn mapper_names(slot: crate::MapperSlot, event: crate::MapperEvent) -> bool {
    match event {
        crate::MapperEvent::Claim => true,
        crate::MapperEvent::Commit(generation) => generation == slot.spec_generation(),
        crate::MapperEvent::Abort(generation) => generation == slot.spec_generation(),
        crate::MapperEvent::Unmap(generation) => generation == slot.spec_generation(),
        crate::MapperEvent::Revoke(generation) => generation == slot.spec_generation(),
        crate::MapperEvent::Finish(generation) => generation == slot.spec_generation(),
    }
}

pub open(crate) spec fn mapper_with(
    slot: crate::MapperSlot,
    state: crate::MapperState,
) -> crate::MapperSlot {
    crate::MapperSlot { state, generation: slot.generation }
}

pub open(crate) spec fn mapper_freed(slot: crate::MapperSlot) -> crate::MapperSlot {
    if slot.generation < u32::MAX {
        crate::MapperSlot {
            state: crate::MapperState::Free,
            generation: (slot.generation + 1) as u32,
        }
    } else {
        mapper_with(slot, crate::MapperState::Retired)
    }
}

pub open(crate) spec fn mapper_listed(
    slot: crate::MapperSlot,
    event: crate::MapperEvent,
) -> Option<crate::MapperSlot> {
    if !mapper_names(slot, event) {
        None
    } else {
        match (slot.state, event) {
            (crate::MapperState::Free, crate::MapperEvent::Claim) => Some(
                mapper_with(slot, crate::MapperState::Reserved),
            ),
            (crate::MapperState::Reserved, crate::MapperEvent::Commit(_)) => Some(
                mapper_with(slot, crate::MapperState::Occupied),
            ),
            (crate::MapperState::Reserved, crate::MapperEvent::Revoke(_)) => Some(
                mapper_with(slot, crate::MapperState::Revoking),
            ),
            (crate::MapperState::Occupied, crate::MapperEvent::Revoke(_)) => Some(
                mapper_with(slot, crate::MapperState::Revoking),
            ),
            (crate::MapperState::Reserved, crate::MapperEvent::Abort(_)) => Some(
                mapper_freed(slot),
            ),
            (crate::MapperState::Occupied, crate::MapperEvent::Unmap(_)) => Some(
                mapper_freed(slot),
            ),
            (crate::MapperState::Revoking, crate::MapperEvent::Finish(_)) => Some(
                mapper_freed(slot),
            ),
            _ => None,
        }
    }
}

pub open spec fn mapper_revoking_refuses(
    slot: crate::MapperSlot,
    event: crate::MapperEvent,
) -> bool {
    slot.spec_state() == crate::MapperState::Revoking && (event is Commit || event is Abort
        || event is Unmap)
}

} // verus!
