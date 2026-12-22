#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

#[verus_verify]
pub const ADDRESS_BYTES: usize = 6;

#[verus_verify]
const TARGET: usize = 0;
#[verus_verify]
const SOURCE: usize = 6;
#[verus_verify]
const KIND: usize = 12;
#[verus_verify]
const HEADER: usize = 14;
#[verus_verify]
const ARP_SENDER: usize = 22;
#[verus_verify]
const ARP_TARGET: usize = 32;

verus! {

pub open spec fn holds(frame: Seq<u8>, at: int, address: Seq<u8>) -> bool {
    at + 6 <= frame.len() && frame.subrange(at, at + 6) == address
}

pub open spec fn is_ip(frame: Seq<u8>) -> bool {
    frame.len() >= 14 && frame[12] == 8 && frame[13] == 0
}

pub open spec fn is_arp(frame: Seq<u8>) -> bool {
    frame.len() >= 14 && frame[12] == 8 && frame[13] == 6
}

// `after` is an IPv4 or ARP `before` whose address at `at` went from `from` to `to`. ARP repeats it
// at `again`. No other byte differs.
pub open spec fn readdressed(
    before: Seq<u8>,
    after: Seq<u8>,
    at: int,
    again: int,
    from: Seq<u8>,
    to: Seq<u8>,
) -> bool {
    &&& is_ip(before) || is_arp(before)
    &&& holds(before, at, from)
    &&& holds(after, at, to)
    &&& is_arp(before) ==> holds(after, again, to)
    &&& after.len() == before.len()
    &&& forall|i: int| 0 <= i < before.len() && !(at <= i < at + 6) && !(is_arp(before) && again <= i
        < again + 6) ==> after[i] == before[i]
}

fn equals(frame: &[u8], at: usize, address: [u8; ADDRESS_BYTES]) -> (r: bool)
    requires
        at <= HEADER,
    ensures
        r == holds(frame@, at as int, address@),
{
    if frame.len() < at + ADDRESS_BYTES {
        return false;
    }
    for index in 0..ADDRESS_BYTES
        invariant
            at <= HEADER,
            at + ADDRESS_BYTES <= frame.len(),
            forall|i: int| 0 <= i < index ==> frame@[at + i] == address@[i],
    {
        if frame[at + index] != address[index] {
            assert(frame@.subrange(at as int, at + 6)[index as int] != address@[index as int]);
            return false;
        }
    }
    assert(frame@.subrange(at as int, at + 6) =~= address@);
    true
}

fn put(frame: &mut [u8], at: usize, address: [u8; ADDRESS_BYTES])
    requires
        at + ADDRESS_BYTES <= old(frame).len(),
    ensures
        final(frame).len() == old(frame).len(),
        holds(final(frame)@, at as int, address@),
        forall|i: int| 0 <= i < old(frame).len() && !(at <= i < at + 6)
            ==> final(frame)@[i] == old(frame)@[i],
{
    let mut index = 0;
    while index < ADDRESS_BYTES
        invariant
            index <= ADDRESS_BYTES,
            at + ADDRESS_BYTES <= frame.len(),
            frame.len() == old(frame).len(),
            forall|i: int| 0 <= i < index ==> frame@[at + i] == address@[i],
            forall|i: int| 0 <= i < frame.len() && !(at <= i < at + 6)
                ==> frame@[i] == old(frame)@[i],
        decreases ADDRESS_BYTES - index,
    {
        frame[at + index] = address[index];
        index += 1;
    }
    assert(frame@.subrange(at as int, at + 6) =~= address@);
}

fn readdress(
    frame: &mut [u8],
    at: usize,
    again: usize,
    from: [u8; ADDRESS_BYTES],
    to: [u8; ADDRESS_BYTES],
) -> (r: bool)
    requires
        at <= SOURCE,
        HEADER <= again <= ARP_TARGET,
    ensures
        r ==> readdressed(old(frame)@, final(frame)@, at as int, again as int, from@, to@),
        !r ==> final(frame)@ == old(frame)@,
{
    if frame.len() < HEADER || !equals(frame, at, from) || frame[KIND] != 8 {
        return false;
    }
    let arp = frame[KIND + 1] == 6;
    if !arp && frame[KIND + 1] != 0 || arp && frame.len() < again + ADDRESS_BYTES {
        return false;
    }
    if arp {
        put(frame, again, to);
    }
    let ghost between = frame@;
    put(frame, at, to);
    proof {
        if arp {
            assert(frame@.subrange(again as int, again + 6)
                =~= between.subrange(again as int, again + 6));
        }
    }
    true
}

// Gives a frame a guest sends the address its box has outside, if it came from the guest's own.
pub fn send(frame: &mut [u8], inside: [u8; ADDRESS_BYTES], outside: [u8; ADDRESS_BYTES]) -> (r:
    bool)
    ensures
        r ==> readdressed(old(frame)@, final(frame)@, 6, 22, inside@, outside@),
        !r ==> final(frame)@ == old(frame)@,
{
    readdress(frame, SOURCE, ARP_SENDER, inside, outside)
}

// Gives a frame for the box with address `outside` the address its guest knows.
pub fn deliver(frame: &mut [u8], inside: [u8; ADDRESS_BYTES], outside: [u8; ADDRESS_BYTES]) -> (r:
    bool)
    ensures
        r ==> readdressed(old(frame)@, final(frame)@, 0, 32, outside@, inside@),
        !r ==> final(frame)@ == old(frame)@,
{
    readdress(frame, TARGET, ARP_TARGET, outside, inside)
}

// An IPv4 or ARP frame for every station.
pub fn is_broadcast(frame: &[u8]) -> (r: bool)
    ensures
        r ==> holds(frame@, 0, seq![0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff]) && (is_ip(frame@)
            || is_arp(frame@)),
{
    let every = [0xff; ADDRESS_BYTES];
    assert(every@ =~= seq![0xffu8, 0xff, 0xff, 0xff, 0xff, 0xff]);
    frame.len() >= HEADER && equals(frame, TARGET, every) && frame[KIND] == 8 && (frame[KIND + 1]
        == 0 || frame[KIND + 1] == 6)
}

} // verus!
