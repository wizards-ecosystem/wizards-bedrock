#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

use crate::Error;

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arena<const F: usize, const B: usize> {
    pub(crate) data: [u8; B],
    pub(crate) lengths: [usize; F],
    pub(crate) used: usize,
    pub(crate) limit: usize,
}

#[verus_verify]
impl<const F: usize, const B: usize> Arena<F, B> {
    #[verus_spec(r =>
        requires limit <= B,
        ensures r.limit == limit, r.used == 0,
            forall|i: int| 0 <= i < F ==> #[trigger] r.lengths@[i] == 0,
    )]
    pub(crate) const fn new(limit: usize) -> Self {
        let lengths = [0; F];
        proof! { crate::proof::lemma_empty(lengths@, F as int); }
        Self {
            data: [0; B],
            lengths,
            used: 0,
            limit,
        }
    }

    #[verus_spec(r =>
        requires index < F,
        ensures
            r <= old(out).len(),
            r > 0 ==> r + offset <= self.lengths@[index as int],
    )]
    pub(crate) fn read(&self, index: usize, offset: usize, out: &mut [u8]) -> usize {
        let available = self.lengths[index].saturating_sub(offset);
        let count = if out.len() < available {
            out.len()
        } else {
            available
        };
        if count != 0 {
            let from = self.start(index) + offset;
            out[..count].copy_from_slice(&self.data[from..from + count]);
        }
        count
    }

    #[verus_spec(r =>
        requires index < F,
        ensures
            r.is_err() ==> *final(self) == *old(self),
            r.is_ok() ==> final(self).used <= old(self).limit,
            r.is_ok() == (bytes.len() == 0 || old(self).used
                - old(self).lengths@[index as int] + offset + bytes.len() <= old(self).limit),
            r matches Ok(n) ==> n == bytes.len(),
    )]
    pub(crate) fn write(
        &mut self,
        index: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<usize, Error> {
        proof! {
            use_type_invariant(&*self);
            crate::proof::lemma_fits(self.lengths@, index as int, F as int);
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(bytes.len()).ok_or(Error::NoSpace)?;
        let old = self.lengths[index];
        let len = if end > old { end } else { old };
        let start = self.resize(index, len)?;
        let at = start + offset;
        self.data[at..at + bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }

    #[verus_spec(r =>
        requires index < F,
        ensures
            r.is_err() == (old(self).used - old(self).lengths@[index as int] + len
                > old(self).limit),
            r.is_err() ==> *final(self) == *old(self),
            r matches Ok(start) ==> start + len <= final(self).used <= old(self).limit
                && final(self).used == old(self).used - old(self).lengths@[index as int] + len
                && final(self).lengths@ == old(self).lengths@.update(index as int, len),
    )]
    pub(crate) fn resize(&mut self, index: usize, len: usize) -> Result<usize, Error> {
        proof! { use_type_invariant(&*self); }
        let start = self.start(index);
        let old = self.lengths[index];
        let kept = self.used - old;
        if len > self.limit - kept {
            return Err(Error::NoSpace);
        }
        let used = kept + len;
        let old_end = start + old;
        let new_end = start + len;
        self.data.copy_within(old_end..self.used, new_end);
        if len > old {
            clear(&mut self.data[old_end..new_end]);
        } else {
            clear(&mut self.data[used..self.used]);
        }
        proof! {
            use_type_invariant(&*self);
            crate::proof::lemma_resize(self.lengths@, index as int, len, F as int);
        }
        resize(&mut self.lengths, &mut self.used, index, len, used);
        Ok(start)
    }
}

#[verus_spec(
    requires index < F,
    ensures
        final(lengths)@ == old(lengths)@.update(index as int, len),
        *final(total) == used,
    no_unwind
)]
fn resize<const F: usize>(
    lengths: &mut [usize; F],
    total: &mut usize,
    index: usize,
    len: usize,
    used: usize,
) {
    lengths[index] = len;
    *total = used;
}

verus! {

impl<const F: usize, const B: usize> Arena<F, B> {
    #[verifier::loop_isolation(false)]
    fn start(&self, index: usize) -> (r: usize)
        requires
            index < F,
        ensures
            r == crate::proof::prefix(self.lengths@, index as int),
            r + self.lengths@[index as int] <= self.used <= self.limit <= B,
    {
        proof { use_type_invariant(self); }
        let mut start = 0usize;
        let mut i = 0;
        while i < index
            invariant
                i <= index,
                start == crate::proof::prefix(self.lengths@, i as int),
            decreases index - i,
        {
            proof { crate::proof::lemma_fits(self.lengths@, i as int, F as int); }
            start += self.lengths[i];
            i += 1;
        }
        proof { crate::proof::lemma_fits(self.lengths@, index as int, F as int); }
        start
    }
}

fn clear(bytes: &mut [u8])
    ensures
        forall|i: int| 0 <= i < final(bytes).len() ==> #[trigger] final(bytes)@[i] == 0,
    no_unwind
{
    let mut i = 0;
    while i < bytes.len()
        invariant
            i <= bytes.len(),
            forall|j: int| 0 <= j < i ==> #[trigger] bytes@[j] == 0,
        decreases bytes.len() - i,
    {
        bytes[i] = 0;
        i += 1;
    }
}

}
