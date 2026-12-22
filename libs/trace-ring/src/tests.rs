use core::sync::atomic::{AtomicBool, Ordering};

use super::{Kind, Record, Ring, WORDS};

const fn numbered(number: u64) -> Record {
    Record {
        kind: Kind::Call,
        processor: 3,
        world: 5,
        thread: 7,
        time: number,
        first: !number,
        second: number << 1,
    }
}

#[test]
fn a_reader_gets_each_record_whole_or_counts_it_lost() {
    let ring = Ring::<8>::new();
    let mut out = [[0; WORDS]; 16];
    for number in 0..11 {
        ring.push(numbered(number));
    }
    // The twelfth write has begun, so the oldest record in the ring may be half gone.
    ring.head.begun.store(12, Ordering::Relaxed);
    let batch = ring.read(1, &mut out);
    assert_eq!((batch.records, batch.next, batch.lost), (7, 11, 3));
    for (words, number) in out[..7].iter().zip(4..) {
        assert_eq!(Record::from_words(*words), Some(numbered(number)));
    }
    assert_eq!(ring.read(11, &mut out).records, 0);

    let ring = Ring::<8>::new();
    let writing = AtomicBool::new(true);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for number in 0..200_000 {
                ring.push(numbered(number));
            }
            writing.store(false, Ordering::Release);
        });
        let (mut position, mut read, mut lost) = (0, 0, 0);
        loop {
            let last = !writing.load(Ordering::Acquire);
            let batch = ring.read(position, &mut out);
            let first = batch.next - batch.records as u64;
            for (words, number) in out[..batch.records].iter().zip(first..) {
                assert_eq!(Record::from_words(*words), Some(numbered(number)));
            }
            read += batch.records as u64;
            lost += batch.lost;
            position = batch.next;
            if last {
                break;
            }
        }
        assert_eq!((position, read + lost), (200_000, 200_000));
    });
}
