use crate::isn::sip_hash;
use crate::ranges::Ranges;
use crate::ring::ByteRing;

#[test]
fn data_held_out_of_order_joins_the_ring_across_its_wrap() {
    let mut storage = [0; 8];
    let mut ring = ByteRing::new(storage.len());
    let mut ranges = Ranges::default();
    ring.append(&mut storage, b"012345").unwrap();
    ring.consume(5).unwrap();

    for (offset, data) in [(3, b"de".as_slice()), (0, b"abc")] {
        let written = ring.write(&mut storage, offset, data).unwrap();
        ranges.insert(offset, written);
    }
    ring.extend(ranges.take_prefix()).unwrap();

    let [first, second] = ring.read(&storage, 0, storage.len()).unwrap();
    assert_eq!(
        (first, second),
        (b"5ab".as_slice(), b"cde".as_slice()),
        "the bytes in order, split where storage ends"
    );
}

#[test]
fn ranges_that_arrive_in_reverse_order_merge() {
    let mut ranges = Ranges::default();
    for offset in [30, 20, 10] {
        ranges.insert(offset, 10);
        assert_eq!(ranges.take_prefix(), 0, "a gap before {offset}");
    }
    ranges.insert(0, 10);
    assert_eq!(ranges.take_prefix(), 40, "one range once the gap is filled");
}

#[test]
fn sip_hash_matches_the_published_vector() {
    let key: [u8; 16] = core::array::from_fn(|index| index as u8);
    let message: [u8; 15] = core::array::from_fn(|index| index as u8);
    assert_eq!(
        sip_hash(u128::from_le_bytes(key), &message),
        0xa129_ca61_49be_45e5,
        "the worked example of the SipHash paper"
    );
}
