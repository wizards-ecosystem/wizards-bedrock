#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use super::{CHUNK, FOOTER, TRAILER, decode, encode, placement};
#[cfg(verus_only)]
use crate::proof::{expand_lines, join_lines, lemma_dense_lines, lemma_join_lines};

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    // The store is too small or did not answer.
    Store,
    Malformed,
}

verus! {

pub const MAGIC: [u8; 8] = *b"WZSPARS1";

pub open spec fn splice(bytes: Seq<u8>, at: int, into: Seq<u8>) -> Seq<u8> {
    bytes.take(at) + into + bytes.skip(at + into.len())
}

// Bytes addressed from zero, of which every whole chunk is contiguous in memory.
pub trait Store {
    spec fn view(&self) -> Seq<u8>;

    fn capacity(&self) -> (r: u64)
        ensures
            r == self.view().len(),
    ;

    fn chunk(&self, at: u64, len: usize) -> (r: Option<&[u8]>)
        requires
            at % 3968 == 0,
            len <= CHUNK,
            at + len <= self.view().len(),
        ensures
            r matches Some(bytes) ==> bytes@ == self.view().subrange(at as int, at + len),
    ;

    fn chunk_mut(&mut self, at: u64, len: usize) -> (r: Option<&mut [u8]>)
        requires
            at % 3968 == 0,
            len <= CHUNK,
            at + len <= old(self).view().len(),
        ensures
            r matches Some(bytes) ==> {
                &&& bytes@ == old(self).view().subrange(at as int, at + len)
                &&& final(self).view() == splice(old(self).view(), at as int, final(bytes)@)
            },
            r is None ==> final(self).view() == old(self).view(),
    ;

    fn read(&self, at: u64, into: &mut [u8]) -> (r: bool)
        requires
            at + old(into).len() <= self.view().len(),
        ensures
            final(into).len() == old(into).len(),
            r ==> final(into)@ == self.view().subrange(at as int, at + old(into).len()),
    ;

    fn write(&mut self, at: u64, bytes: &[u8]) -> (r: bool)
        requires
            at + bytes.len() <= old(self).view().len(),
        ensures
            final(self).view().len() == old(self).view().len(),
            r ==> final(self).view() == splice(old(self).view(), at as int, bytes@),
    ;
}

pub open spec fn word(bytes: Seq<u8>, at: int) -> u32 {
    bytes[at] as u32 | (bytes[at + 1] as u32) << 8 | (bytes[at + 2] as u32) << 16
        | (bytes[at + 3] as u32) << 24
}

pub open spec fn long(bytes: Seq<u8>, at: int) -> u64 {
    word(bytes, at) as u64 | (word(bytes, at + 4) as u64) << 32
}

// What `raw` bytes were before packing, read from the last chunk to the first. `last` numbers from
// one the last chunk that carries a trailer.
#[verifier::opaque]
pub open spec fn expand(bytes: Seq<u8>, raw: int, last: int) -> Option<Seq<u8>>
    decreases raw,
{
    if raw <= 0 {
        if bytes.len() == 0 && last == 0 { Some(seq![]) } else { None }
    } else {
        let len = (raw - 1) % 3968 + 1;
        let at = raw - len;
        if last == at / 3968 + 1 {
            let trailer = bytes.len() - 16;
            let previous = word(bytes, trailer);
            let mask = long(bytes, trailer + 8);
            let start = trailer - word(bytes, trailer + 4);
            if trailer < 0 || mask == 0 || previous >= last || start < 0 || start > at
                || len != 3968 || trailer - start > 3968 - 64 {
                None
            } else {
                match expand_lines(mask as int, bytes.subrange(start, trailer), 62) {
                    Some(chunk) => join_lines(
                        expand(bytes.take(start), at, previous as int),
                        chunk,
                    ),
                    None => None,
                }
            }
        } else {
            let start = bytes.len() - len;
            if start < 0 || start > at {
                None
            } else {
                join_lines(expand(bytes.take(start), at, last), bytes.skip(start))
            }
        }
    }
}

pub open spec fn unframe(bytes: Seq<u8>, raw: int) -> Option<Seq<u8>> {
    let end = bytes.len() - 20;
    let last = word(bytes, end + 16);
    if end < 0 || bytes.subrange(end, end + 8) != MAGIC@ || long(bytes, end + 8) != raw || last == 0
        || last > raw / 3968 {
        None
    } else {
        expand(bytes.take(end), raw, last as int)
    }
}

proof fn lemma_sparse_step(
    before: Seq<u8>,
    data: Seq<u8>,
    trailer: Seq<u8>,
    at: int,
    original: Seq<u8>,
    chunk: Seq<u8>,
)
    requires
        0 <= at,
        at % 3968 == 0,
        before.len() <= at,
        trailer.len() == 16,
        data.len() <= 3968 - 64,
        word(trailer, 4) == data.len(),
        long(trailer, 8) != 0,
        word(trailer, 0) <= at / 3968,
        expand(before, at, word(trailer, 0) as int) == Some(original),
        expand_lines(long(trailer, 8) as int, data, 62) == Some(chunk),
    ensures
        expand(before + data + trailer, at + 3968, at / 3968 + 1) == Some(original + chunk),
{
    reveal(expand);
    let bytes = before + data + trailer;
    let end = bytes.len() - 16;
    assert(forall|i: int| 0 <= i < 16 ==> bytes[end + i] == trailer[i]);
    assert((at + 3968 - 1) % 3968 + 1 == 3968);
    assert(bytes.subrange(before.len() as int, end) =~= data);
    assert(bytes.take(before.len() as int) =~= before);
}

proof fn lemma_dense_step(before: Seq<u8>, data: Seq<u8>, at: int, last: int, original: Seq<u8>)
    requires
        0 <= at,
        at % 3968 == 0,
        before.len() <= at,
        0 < data.len() <= 3968,
        last <= at / 3968,
        expand(before, at, last) == Some(original),
    ensures
        expand(before + data, at + data.len(), last) == Some(original + data),
{
    reveal(expand);
    let bytes = before + data;
    assert((at + data.len() - 1) % 3968 + 1 == data.len());
    assert(bytes.skip(before.len() as int) =~= data);
    assert(bytes.take(before.len() as int) =~= before);
}

fn read_word(bytes: &[u8], at: usize) -> (r: u32)
    requires
        at + 4 <= bytes.len(),
    ensures
        r == word(bytes@, at as int),
{
    u32::from(bytes[at]) | u32::from(bytes[at + 1]) << 8 | u32::from(bytes[at + 2]) << 16
        | u32::from(bytes[at + 3]) << 24
}

fn read_long(bytes: &[u8], at: usize) -> (r: u64)
    requires
        at + 8 <= bytes.len(),
    ensures
        r == long(bytes@, at as int),
{
    u64::from(read_word(bytes, at)) | u64::from(read_word(bytes, at + 4)) << 32
}

fn put_word(bytes: &mut [u8], at: usize, value: u32)
    requires
        at + 4 <= old(bytes).len(),
    ensures
        final(bytes).len() == old(bytes).len(),
        word(final(bytes)@, at as int) == value,
        forall|i: int| 0 <= i < old(bytes).len() && !(at <= i < at + 4)
            ==> final(bytes)@[i] == old(bytes)@[i],
{
    bytes[at] = value as u8;
    bytes[at + 1] = (value >> 8) as u8;
    bytes[at + 2] = (value >> 16) as u8;
    bytes[at + 3] = (value >> 24) as u8;
    assert(value as u8 as u32 | ((value >> 8) as u8 as u32) << 8
        | ((value >> 16) as u8 as u32) << 16 | ((value >> 24) as u8 as u32) << 24 == value)
        by (bit_vector);
}

fn put_long(bytes: &mut [u8], at: usize, value: u64)
    requires
        at + 8 <= old(bytes).len(),
    ensures
        final(bytes).len() == old(bytes).len(),
        long(final(bytes)@, at as int) == value,
        forall|i: int| 0 <= i < old(bytes).len() && !(at <= i < at + 8)
            ==> final(bytes)@[i] == old(bytes)@[i],
{
    put_word(bytes, at, value as u32);
    put_word(bytes, at + 4, (value >> 32) as u32);
    assert(value as u32 as u64 | ((value >> 32) as u32 as u64) << 32 == value) by (bit_vector);
}

fn trailer(previous: u32, bytes: u32, mask: u64) -> (r: [u8; TRAILER as usize])
    ensures
        word(r@, 0) == previous,
        word(r@, 4) == bytes,
        long(r@, 8) == mask,
{
    let mut trailer = [0u8; TRAILER as usize];
    put_word(&mut trailer, 0, previous);
    put_word(&mut trailer, 4, bytes);
    put_long(&mut trailer, 8, mask);
    trailer
}

fn footer(raw: u64, last: u32) -> (r: [u8; FOOTER as usize])
    ensures
        r@.take(8) == MAGIC@,
        long(r@, 8) == raw,
        word(r@, 16) == last,
{
    let mut footer = [0u8; FOOTER as usize];
    footer[..8].copy_from_slice(&MAGIC);
    let ghost start = footer@;
    put_long(&mut footer, 8, raw);
    put_word(&mut footer, 16, last);
    assert(footer@.take(8) =~= start.take(8));
    assert(start.take(8) =~= MAGIC@);
    footer
}

// The first `at` of the bytes `before` held are packed into the first `end`, and the rest are intact.
spec fn packing(before: Seq<u8>, now: Seq<u8>, at: int, end: int, last: int) -> bool {
    &&& now.len() == before.len()
    &&& 0 <= end <= at <= before.len()
    &&& now.skip(at) == before.skip(at)
    &&& last == 0 ==> end == at && now == before
    &&& last != 0 ==> end + 20 < at
    &&& 0 <= last <= at / 3968
    &&& expand(now.take(end), at, last) == Some(before.take(at))
}

// The first `end` bytes stand for what is missing before the restored `left..raw`.
spec fn unpacking(
    before: Seq<u8>,
    now: Seq<u8>,
    whole: Option<Seq<u8>>,
    raw: int,
    left: int,
    end: int,
    last: int,
) -> bool {
    &&& now.len() == before.len()
    &&& 0 <= end <= left <= raw <= before.len()
    &&& now.take(end) == before.take(end)
    &&& now.skip(raw) == before.skip(raw)
    &&& whole == join_lines(expand(before.take(end), left, last), now.subrange(left, raw))
}

proof fn lemma_packed(
    before: Seq<u8>,
    now: Seq<u8>,
    data: Seq<u8>,
    trailer: Seq<u8>,
    at: int,
    len: int,
    end: int,
    last: int,
)
    requires
        packing(before, now, at, end, last),
        at % 3968 == 0,
        0 < len <= 3968,
        at + len <= before.len(),
        if trailer.len() == 0 {
            data == before.subrange(at, at + len)
        } else {
            &&& len == 3968
            &&& trailer.len() == 16
            &&& data.len() <= 3968 - 64
            &&& word(trailer, 0) == last
            &&& word(trailer, 4) == data.len()
            &&& long(trailer, 8) != 0
            &&& expand_lines(long(trailer, 8) as int, data, 62)
                == Some(before.subrange(at, at + len))
        },
    ensures
        packing(
            before,
            splice(splice(now, end, data), end + data.len(), trailer),
            at + len,
            end + data.len() + trailer.len(),
            if trailer.len() == 0 { last } else { at / 3968 + 1 },
        ),
{
    let chunk = before.subrange(at, at + len);
    let packed = now.take(end);
    let after = splice(splice(now, end, data), end + data.len(), trailer);
    assert(after.take(end + data.len() + trailer.len()) =~= packed + data + trailer);
    assert(before.take(at + len) =~= before.take(at) + chunk);
    assert(after.skip(at + len) =~= now.skip(at).skip(len));
    assert(before.skip(at + len) =~= before.skip(at).skip(len));
    if trailer.len() == 0 {
        assert(packed + data + trailer =~= packed + data);
        lemma_dense_step(packed, data, at, last, before.take(at));
        if last == 0 {
            assert(after =~= before);
        }
    } else {
        lemma_sparse_step(packed, data, trailer, at, before.take(at), chunk);
    }
}

fn pack_chunk<S: Store>(store: &mut S, at: u64, len: usize, end: u64, last: u32) -> (r: Result<
    (u64, u32),
    Refusal,
>)
    requires
        at % 3968 == 0,
        0 < len <= CHUNK,
        at + len <= old(store).view().len(),
        end <= at,
    ensures
        final(store).view().len() == old(store).view().len(),
        r matches Ok((next, number)) ==> forall|before| #[trigger]
            packing(before, old(store).view(), at as int, end as int, last as int) ==> packing(
                before, final(store).view(), at + len, next as int, number as int,
            ),
{
    let ghost now = store.view();
    let mut buffer = [0u8; CHUNK];
    let Some(source) = store.chunk(at, len) else {
        return Err(Refusal::Store);
    };
    let ghost chunk = source@;
    let (mask, bytes) = if len == CHUNK {
        let Some(encoded) = encode(source, &mut buffer) else {
            return Err(Refusal::Store);
        };
        encoded
    } else {
        buffer[..len].copy_from_slice(source);
        (0, len)
    };
    let ghost data = buffer@.take(bytes as int);
    proof {
        if mask == 0 && len == CHUNK {
            lemma_dense_lines(data, 62);
        }
        assert forall|before| #[trigger]
            packing(before, now, at as int, end as int, last as int)
            implies before.subrange(at as int, at + len) == chunk by {
            assert(now.subrange(at as int, at + len) =~= now.skip(at as int).take(len as int));
            assert(before.subrange(at as int, at + len)
                =~= before.skip(at as int).take(len as int));
        }
    }
    let Some(next) = placement(at, len, end, bytes, mask) else {
        return Err(Refusal::Store);
    };
    if !store.write(end, &buffer[..bytes]) {
        return Err(Refusal::Store);
    }
    if mask == 0 {
        proof {
            let after = store.view();
            assert(splice(after, end + bytes, Seq::empty()) =~= after);
            assert forall|before| #[trigger]
                packing(before, now, at as int, end as int, last as int)
                implies packing(before, after, at + len, next as int, last as int) by {
                lemma_packed(
                    before, now, data, Seq::empty(), at as int, len as int, end as int,
                    last as int,
                );
            }
        }
        return Ok((next, last));
    }
    let number = at / CHUNK as u64 + 1;
    if number > u64::from(u32::MAX) {
        return Err(Refusal::Store);
    }
    let trailer = trailer(last, bytes as u32, mask);
    if !store.write(end + bytes as u64, &trailer) {
        return Err(Refusal::Store);
    }
    proof {
        assert forall|before| #[trigger] packing(before, now, at as int, end as int, last as int)
            implies packing(before, store.view(), at + len, next as int, number as int) by {
            lemma_packed(
                before, now, data, trailer@, at as int, len as int, end as int, last as int,
            );
        }
    }
    Ok((next, number as u32))
}

// Shrinks the first `raw` bytes where they lie. A length below `raw` ends in a footer.
pub fn pack<S: Store>(store: &mut S, raw: u64) -> (r: Result<u64, Refusal>)
    ensures
        final(store).view().len() == old(store).view().len(),
        r matches Ok(packed) ==> {
            let (before, after) = (old(store).view(), final(store).view());
            &&& packed <= raw <= before.len()
            &&& after.skip(raw as int) == before.skip(raw as int)
            &&& packed == raw ==> after == before
            &&& packed < raw ==> unframe(after.take(packed as int), raw as int)
                == Some(before.take(raw as int))
        },
{
    if raw > store.capacity() {
        return Err(Refusal::Store);
    }
    let ghost before = store.view();
    let mut last = 0u32;
    let mut at = 0u64;
    let mut end = 0u64;
    proof {
        reveal(expand);
        assert(before.take(0) =~= seq![]);
    }
    while at < raw
        invariant
            before == old(store).view(),
            store.view().len() == before.len(),
            at <= raw <= before.len(),
            at % 3968 == 0 || at == raw,
            packing(before, store.view(), at as int, end as int, last as int),
        decreases raw - at,
    {
        let len = (raw - at).min(CHUNK as u64) as usize;
        match pack_chunk(store, at, len, end, last) {
            Ok((next, number)) => {
                end = next;
                last = number;
            },
            Err(refusal) => return Err(refusal),
        }
        at += len as u64;
    }
    if last == 0 {
        return Ok(end);
    }
    let footer = footer(raw, last);
    let ghost now = store.view();
    if !store.write(end, &footer) {
        return Err(Refusal::Store);
    }
    proof {
        let whole = store.view().take(end + 20);
        assert(whole =~= now.take(end as int) + footer@);
        assert(whole.subrange(end as int, end + 8) =~= footer@.take(8));
        assert(whole.take(end as int) =~= now.take(end as int));
        assert(long(whole, end + 8) == long(footer@, 8));
        assert(word(whole, end + 16) == word(footer@, 16));
        assert(store.view().skip(raw as int) =~= now.skip(raw as int));
    }
    Ok(end + FOOTER)
}

// The chunk that ends at `left` in terms of what comes before it.
proof fn lemma_last_chunk(
    bytes: Seq<u8>,
    left: int,
    at: int,
    last: int,
    count: int,
    previous: int,
    mask: int,
)
    requires
        0 < left,
        at == left - ((left - 1) % 3968 + 1),
        if last == at / 3968 + 1 {
            &&& bytes.len() >= 16
            &&& previous == word(bytes, bytes.len() - 16)
            &&& count == word(bytes, bytes.len() - 12)
            &&& mask == long(bytes, bytes.len() - 8)
        } else {
            &&& previous == last
            &&& count == left - at
        },
    ensures
        ({
            let sparse = last == at / 3968 + 1;
            let payload = bytes.len() - if sparse { 16int } else { 0int };
            let start = payload - count;
            let fits = 0 <= start <= at && if sparse {
                mask != 0 && previous < last && left - at == 3968 && count <= 3968 - 64
            } else {
                true
            };
            let chunk = if sparse {
                expand_lines(mask, bytes.subrange(start, payload), 62)
            } else {
                Some(bytes.subrange(start, payload))
            };
            &&& !fits ==> expand(bytes, left, last) is None
            &&& fits && chunk is None ==> expand(bytes, left, last) is None
            &&& fits && chunk is Some ==> expand(bytes, left, last)
                == join_lines(expand(bytes.take(start), at, previous), chunk->Some_0)
        }),
{
    reveal(expand);
    if last != at / 3968 + 1 && bytes.len() >= count {
        assert(bytes.skip(bytes.len() - count) =~= bytes.subrange(bytes.len() - count,
            bytes.len() as int));
    }
}

proof fn lemma_unpacked(
    before: Seq<u8>,
    now: Seq<u8>,
    whole: Option<Seq<u8>>,
    chunk: Seq<u8>,
    raw: int,
    left: int,
    end: int,
    last: int,
    at: int,
    start: int,
    previous: int,
)
    requires
        unpacking(before, now, whole, raw, left, end, last),
        chunk.len() == left - at,
        0 <= start <= at < left,
        start <= end,
        expand(before.take(end), left, last) == join_lines(
            expand(before.take(end).take(start), at, previous),
            chunk,
        ),
    ensures
        unpacking(before, splice(now, at, chunk), whole, raw, at, start, previous),
{
    let after = splice(now, at, chunk);
    let done = now.subrange(left, raw);
    let prefix = expand(before.take(end).take(start), at, previous);
    assert(before.take(end).take(start) =~= before.take(start));
    assert(after.take(start) =~= now.take(end).take(start));
    lemma_join_lines(prefix, chunk, done);
    assert(after.subrange(at, raw) =~= chunk + done);
    assert(after.skip(raw) =~= now.skip(raw));
}

fn unpack_chunk<S: Store>(store: &mut S, left: u64, end: u64, last: u32) -> (r: Result<
    (u64, u64, u32),
    Refusal,
>)
    requires
        0 < left,
        end <= left <= old(store).view().len(),
    ensures
        final(store).view().len() == old(store).view().len(),
        r matches Ok((at, start, previous)) ==> at < left && forall|before, whole, raw| #[trigger]
            unpacking(
                before, old(store).view(), whole, raw, left as int, end as int, last as int,
            ) ==> unpacking(
                before, final(store).view(), whole, raw, at as int, start as int, previous as int,
            ),
        r == Err::<(u64, u64, u32), _>(Refusal::Malformed) ==> expand(
            old(store).view().take(end as int), left as int, last as int,
        ) is None,
{
    let len = ((left - 1) % CHUNK as u64 + 1) as usize;
    let at = left - len as u64;
    let ghost now = store.view();
    let ghost bytes = now.take(end as int);
    proof {
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(left - 1, 3968);
        assert(at == 3968 * ((left - 1) / 3968));
        assert(at % 3968 == 0);
    }
    let sparse = u64::from(last) == at / CHUNK as u64 + 1;
    let (payload, count, mask, previous) = if sparse {
        let Some(payload) = end.checked_sub(TRAILER) else {
            assert(expand(bytes, left as int, last as int) is None) by {
                reveal(expand);
            }
            return Err(Refusal::Malformed);
        };
        let mut trailer = [0u8; TRAILER as usize];
        if !store.read(payload, &mut trailer) {
            return Err(Refusal::Store);
        }
        assert(bytes.subrange(payload as int, end as int) =~= trailer@);
        assert(forall|i: int| #![trigger trailer@[i]]
            0 <= i < 16 ==> bytes[payload + i] == trailer@[i]);
        (
            payload,
            read_word(&trailer, 4) as usize,
            read_long(&trailer, 8),
            read_word(&trailer, 0),
        )
    } else {
        (end, len, 0, last)
    };
    proof {
        lemma_last_chunk(
            bytes, left as int, at as int, last as int, count as int, previous as int, mask as int,
        );
    }
    if sparse && (mask == 0 || previous >= last) {
        return Err(Refusal::Malformed);
    }
    let Some(start) = payload.checked_sub(count as u64) else {
        return Err(Refusal::Malformed);
    };
    if placement(at, len, start, count, mask).is_none() {
        return Err(Refusal::Malformed);
    }
    let mut buffer = [0u8; CHUNK];
    if !store.read(start, &mut buffer[..count]) {
        return Err(Refusal::Store);
    }
    assert(buffer@.take(count as int) =~= bytes.subrange(start as int, payload as int));
    let Some(chunk) = store.chunk_mut(at, len) else {
        return Err(Refusal::Store);
    };
    if !sparse {
        chunk.copy_from_slice(&buffer[..count]);
    } else if !decode(mask, &buffer[..count], chunk) {
        return Err(Refusal::Malformed);
    }
    let ghost restored = chunk@;
    proof {
        assert forall|before, whole, raw| #[trigger]
            unpacking(before, now, whole, raw, left as int, end as int, last as int)
            implies unpacking(
                before, splice(now, at as int, restored), whole, raw, at as int, start as int,
                previous as int,
            ) by {
            lemma_unpacked(
                before, now, whole, restored, raw, left as int, end as int, last as int, at as int,
                start as int, previous as int,
            );
        }
    }
    Ok((at, start, previous))
}

// Restores the `raw` bytes that `packed` bytes stand for, from the last chunk to the first.
pub fn unpack<S: Store>(store: &mut S, packed: u64, raw: u64) -> (r: Result<(), Refusal>)
    ensures
        final(store).view().len() == old(store).view().len(),
        r is Ok ==> {
            let (before, after) = (old(store).view(), final(store).view());
            &&& packed <= raw <= before.len()
            &&& unframe(before.take(packed as int), raw as int) == Some(after.take(raw as int))
            &&& after.skip(raw as int) == before.skip(raw as int)
        },
        r == Err::<(), _>(Refusal::Malformed) ==> packed <= raw <= old(store).view().len()
            && unframe(old(store).view().take(packed as int), raw as int) is None,
{
    if packed > raw || raw > store.capacity() {
        return Err(Refusal::Store);
    }
    let ghost before = store.view();
    let ghost framed = before.take(packed as int);
    let ghost whole = unframe(framed, raw as int);
    let Some(body) = packed.checked_sub(FOOTER) else {
        return Err(Refusal::Malformed);
    };
    let mut footer = [0u8; FOOTER as usize];
    if !store.read(body, &mut footer) {
        return Err(Refusal::Store);
    }
    let mut magic = [0u8; 8];
    magic.copy_from_slice(&footer[..8]);
    let mut last = read_word(&footer, 16);
    proof {
        assert(framed.subrange(body as int, packed as int) =~= footer@);
        assert(forall|i: int| #![trigger footer@[i]]
            0 <= i < 20 ==> framed[body + i] == footer@[i]);
        assert(framed.subrange(body as int, body + 8) =~= magic@);
        assert(framed.take(body as int) =~= before.take(body as int));
    }
    if magic != MAGIC || read_long(&footer, 8) != raw || last == 0
        || u64::from(last) > raw / CHUNK as u64 {
        return Err(Refusal::Malformed);
    }
    let mut left = raw;
    let mut end = body;
    proof {
        assert(before.subrange(raw as int, raw as int) =~= seq![]);
        assert(magic@ =~= MAGIC@);
        assert(whole == expand(before.take(body as int), raw as int, last as int));
        if let Some(bytes) = whole {
            assert(bytes + Seq::<u8>::empty() =~= bytes);
        }
    }
    while left > 0
        invariant
            store.view().len() == before.len(),
            unpacking(
                before, store.view(), whole, raw as int, left as int, end as int, last as int,
            ),
            before == old(store).view(),
            packed <= raw <= before.len(),
            whole == unframe(before.take(packed as int), raw as int),
        decreases left,
    {
        match unpack_chunk(store, left, end, last) {
            Ok((at, start, previous)) => {
                left = at;
                end = start;
                last = previous;
            },
            Err(refusal) => return Err(refusal),
        }
    }
    proof {
        reveal(expand);
        assert(store.view().take(raw as int) =~= seq![] + store.view().subrange(0, raw as int));
    }
    if end != 0 || last != 0 {
        return Err(Refusal::Malformed);
    }
    Ok(())
}

} // verus!
