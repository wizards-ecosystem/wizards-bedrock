#[cfg(verus_only)]
use crate::proof::{expand_lines, join_lines, mask_limit, zero_line};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

mod stream;

pub use stream::{MAGIC, Refusal, Store, pack, unpack};
#[cfg(verus_only)]
pub use stream::{expand, long, splice, unframe, word};

#[verus_verify]
pub const CHUNK: usize = 3968;
#[verus_verify]
const TRAILER: u64 = 16;
#[verus_verify]
const FOOTER: u64 = 20;
#[verus_verify]
const LINE: usize = 64;

#[verus_spec(r =>
    ensures
        r.is_some() == (
            encoded <= at && at + len <= u64::MAX && 0 < len <= CHUNK
            && if mask == 0 { bytes == len } else { len == CHUNK && bytes + 64 <= len }
        ),
        r matches Some(next) ==> {
            &&& encoded <= at
            &&& next == encoded + bytes + if mask == 0 { 0int } else { TRAILER as int }
            &&& next <= at + len <= u64::MAX
            &&& mask != 0 || encoded + FOOTER < at ==> next + FOOTER < at + len
        },
)]
fn placement(at: u64, len: usize, encoded: u64, bytes: usize, mask: u64) -> Option<u64> {
    if encoded > at || len == 0 || len > CHUNK || len as u64 > u64::MAX - at {
        return None;
    }
    if mask == 0 {
        if bytes != len {
            return None;
        }
        Some(encoded + bytes as u64)
    } else {
        if len != CHUNK || bytes > CHUNK - LINE {
            return None;
        }
        Some(encoded + bytes as u64 + TRAILER)
    }
}

#[verus_spec(
    requires
        line.len() == LINE,
        at + LINE <= old(dst).len(),
    ensures
        final(dst).len() == old(dst).len(),
        final(dst)@ == old(dst)@.take(at as int) + line@ + old(dst)@.skip(at + LINE),
)]
fn put(dst: &mut [u8], at: usize, line: &[u8]) {
    let (_, suffix) = dst.split_at_mut(at);
    let (into, _) = suffix.split_at_mut(LINE);
    into.copy_from_slice(line);
    proof! {
        assert(dst@ =~= old(dst)@.take(at as int) + line@ + old(dst)@.skip(at + LINE));
    }
}

verus! {

fn empty(line: &[u8]) -> (r: bool)
    requires line.len() == LINE,
    ensures r == (line@ == zero_line()),
{
    let mut i = 0;
    while i < LINE
        invariant
            line.len() == LINE,
            i <= LINE,
            forall|j: int| 0 <= j < i ==> #[trigger] line@[j] == 0,
        decreases LINE - i,
    {
        if line[i] != 0 {
            assert(zero_line()[i as int] == 0);
            return false;
        }
        i += 1;
    }
    assert(line@ =~= zero_line());
    true
}

fn encode(src: &[u8], dst: &mut [u8; CHUNK]) -> (r: Option<(u64, usize)>)
    ensures
        r.is_some() == (src.len() == CHUNK),
        r matches Some((mask, n)) ==> {
            &&& n <= CHUNK
            &&& if mask == 0 { n == CHUNK } else { n + 64 <= CHUNK }
            &&& expand_lines(mask as int, final(dst)@.take(n as int), 62) == Some(src@)
        },
{
    if src.len() != CHUNK {
        return None;
    }
    assert(1u64 << 0u64 == 1u64) by (bit_vector);
    let mut mask = 0u64;
    let mut n = 0usize;
    let mut i = 0usize;
    while i < CHUNK / LINE
        invariant
            src.len() == CHUNK,
            i <= 62,
            mask < mask_limit(i as int),
            if mask == 0 { n == i * LINE } else { n + LINE <= i * LINE },
            expand_lines(mask as int, dst@.take(n as int), i as int) == Some(src@.take(i * LINE)),
        decreases 62 - i,
    {
        let line = src.split_at(i * LINE).1.split_at(LINE).0;
        proof {
            crate::proof::lemma_mask_limit(i as u64);
            assert(src@.take((i + 1) * LINE) =~= src@.take(i * LINE) + line@);
        }
        mask *= 2;
        if empty(line) {
            mask += 1;
        } else {
            let ghost prior = dst@.take(n as int);
            put(dst, n, line);
            assert(dst@.take((n + LINE) as int) =~= prior + line@);
            n += LINE;
            assert(dst@.take(n as int).take(n - LINE) =~= prior);
            assert(dst@.take(n as int).skip(n - LINE) =~= line@);
        }
        i += 1;
    }
    assert(src@.take(3968) =~= src@);
    Some((mask, n))
}

fn decode(bits: u64, src: &[u8], dst: &mut [u8]) -> (r: bool)
    ensures
        final(dst).len() == old(dst).len(),
        r == (old(dst).len() == CHUNK && expand_lines(bits as int, src@, 62).is_some()),
        r ==> expand_lines(bits as int, src@, 62) == Some(final(dst)@),
{
    if dst.len() != CHUNK {
        return false;
    }
    let mut mask = bits;
    let zero = [0u8; LINE];
    assert(zero@ =~= zero_line());
    let mut i = CHUNK / LINE;
    let mut n = src.len();
    let ghost original = expand_lines(mask as int, src@, 62);
    assert(dst@.skip(3968) =~= Seq::<u8>::empty());
    assert(src@.take(n as int) =~= src@);
    while i > 0
        invariant
            zero@ == zero_line(),
            original == expand_lines(bits as int, src@, 62),
            old(dst).len() == CHUNK,
            dst.len() == CHUNK,
            i <= 62,
            n <= src.len(),
            original == join_lines(
                expand_lines(mask as int, src@.take(n as int), i as int),
                dst@.skip(i * LINE),
            ),
        decreases i,
    {
        let ghost suffix = dst@.skip(i * LINE);
        let line = if mask % 2 == 1 {
            zero.as_slice()
        } else {
            if n < LINE {
                return false;
            }
            assert(src@.take(n as int).take(n - LINE) =~= src@.take(n - LINE));
            n -= LINE;
            let bytes = src.split_at(n).1.split_at(LINE).0;
            assert(src@.take(n + LINE).skip(n as int) =~= bytes@);
            bytes
        };
        mask /= 2;
        i -= 1;
        let ghost prior = expand_lines(mask as int, src@.take(n as int), i as int);
        put(dst, i * LINE, line);
        assert(dst@.skip(i * LINE) =~= line@ + suffix);
        proof { crate::proof::lemma_join_lines(prior, line@, suffix); }
        assert(original == join_lines(prior, dst@.skip(i * LINE)));
    }
    assert(dst@.skip(0) =~= dst@);
    mask == 0 && n == 0
}

} // verus!
