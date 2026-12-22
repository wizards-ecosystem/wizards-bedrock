use core::cell::RefCell;

use super::{CONSUMED, Consumer, Error, Layout, Memory, Message, PRODUCED, Producer};

const LAYOUT: Layout = Layout::new(4, 64);

type Bytes = RefCell<[u8; LAYOUT.bytes()]>;

impl Memory for &Bytes {
    fn load(&self, at: usize) -> u32 {
        let mut word = [0; 4];
        self.read(at, &mut word);
        u32::from_le_bytes(word)
    }

    fn store(&mut self, at: usize, value: u32) {
        self.write(at, &value.to_le_bytes());
    }

    fn read(&self, at: usize, into: &mut [u8]) {
        into.copy_from_slice(&self.borrow()[at..][..into.len()]);
    }

    fn write(&mut self, at: usize, bytes: &[u8]) {
        self.borrow_mut()[at..][..bytes.len()].copy_from_slice(bytes);
    }
}

#[test]
fn a_full_ring_wraps_in_order_and_a_wild_peer_is_refused() {
    let bytes: Bytes = RefCell::new([0; LAYOUT.bytes()]);
    let mut producer = Producer::new(&bytes, LAYOUT);
    let mut consumer = Consumer::new(&bytes, LAYOUT);
    let mut into = [0; LAYOUT.message_bytes()];
    let mut sent = 0;
    let mut received = 0;
    for _ in 0..5 {
        while producer.push(u16::from(sent) + 300, &[sent, !sent]) == Ok(true) {
            sent += 1;
        }
        assert_eq!(
            sent - received,
            4,
            "a full ring holds exactly its slot count"
        );
        assert!(!producer.publish(), "an awake consumer asked for a raise");
        for _ in 0..3 {
            let message = Message {
                kind: u16::from(received) + 300,
                length: 2,
            };
            assert_eq!(
                consumer.pop(&mut into),
                Ok(Some(message)),
                "message {received}"
            );
            assert_eq!(
                into[..2],
                [received, !received],
                "the bytes of message {received}"
            );
            received += 1;
        }
        assert_eq!(producer.prepare_sleep(), Ok(true), "no slot was released");
        assert!(
            consumer.release(),
            "a producer that waits for room slept on"
        );
        producer.end_sleep();
    }

    (&bytes).store(CONSUMED, u32::from(sent) + 1);
    assert_eq!(
        producer.prepare_sleep(),
        Err(Error::Index),
        "released more than was published"
    );
    assert!(
        consumer
            .pop(&mut into)
            .is_ok_and(|message| message.is_some()),
        "the last message stays readable"
    );
    (&bytes).store(PRODUCED, u32::from(received) + 5);
    assert_eq!(
        consumer.pop(&mut into),
        Err(Error::Index),
        "more messages than slots"
    );
    (&bytes).store(LAYOUT.slot(u32::from(received) + 1), 61);
    (&bytes).store(PRODUCED, u32::from(received) + 2);
    assert_eq!(
        consumer.pop(&mut into),
        Err(Error::Length),
        "a message past its slot"
    );
}
